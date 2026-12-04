//! The HTTP surface: `POST /sign` answers the AMS Mescal signing requests from
//! the store daemons with the SAP signature; `GET /healthz` is the heartbeat
//! the boot evidence can check. Listens on the loopback address only
//! (`127.0.0.1:8099`) — sapd is meant to be reached from the phone's own
//! processes, never from another machine.
//!
//! The signer is built lazily behind a lock (the first `/sign` may have to do
//! the SAP setup handshake if the warm-up before Wi-Fi failed). A failed sign
//! drops the signer so the next request rebuilds it — the reference `signer.go`
//! `get`/`drop` behaviour.

use crate::signer::{Config, Signer};
use anyhow::Context;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

pub const LISTEN_ADDR: &str = "127.0.0.1:8099";
const MAX_BODY: usize = 1 << 20;

pub struct Service {
    config: Config,
    home_override: Option<std::path::PathBuf>,
    signer: std::sync::Mutex<Option<Signer>>,
}

impl Service {
    pub fn new(config: Config, home_override: Option<std::path::PathBuf>) -> Service {
        Service { config, home_override, signer: std::sync::Mutex::new(None) }
    }

    /// Build the signer if absent (the SAP setup handshake talks to Apple).
    fn get_signer(&self) -> crate::Result<std::sync::MutexGuard<'_, Option<Signer>>> {
        let mut guard = self
            .signer
            .lock()
            .map_err(|_| anyhow::anyhow!("signer lock poisoned"))?;
        if guard.is_none() {
            let signer = Signer::new(&self.config, self.home_override.clone())?;
            *guard = Some(signer);
        }
        Ok(guard)
    }

    fn drop_signer(&self) {
        if let Ok(mut guard) = self.signer.lock() {
            *guard = None;
        }
    }

    /// Sign `body`, dropping and rebuilding the signer once if a sign fails
    /// (the emulator may be wedged after a bad handshake).
    fn sign(&self, body: &[u8]) -> crate::Result<Vec<u8>> {
        match self.try_sign(body) {
            Ok(sig) => Ok(sig),
            Err(first) => {
                self.drop_signer();
                self.try_sign(body).map_err(|_| first)
            }
        }
    }

    fn try_sign(&self, body: &[u8]) -> crate::Result<Vec<u8>> {
        let mut guard = self.get_signer()?;
        let signer = guard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("signer unavailable"))?;
        signer.sign(body)
    }

    /// The warm-up: build the signer once in the background so the first real
    /// request is fast. Failing here is fine — the first `/sign` rebuilds it.
    pub fn warm(&self) -> std::thread::JoinHandle<()> {
        let config = self.config.clone();
        let home = self.home_override.clone();
        let service = Service::new(config, home);
        std::thread::spawn(move || match service.get_signer() {
            Ok(_) => log("sapd: signer ready"),
            Err(e) => log(&format!("warning: initial signer setup failed (will retry on first request): {e:#}")),
        })
    }

    /// Serve until the process is stopped. The listener is bound to the
    /// loopback address; each request is answered on its own connection.
    pub fn serve(&self) -> crate::Result<()> {
        let listener = TcpListener::bind(LISTEN_ADDR).context("bind 127.0.0.1:8099")?;
        log(&format!("sapd: listening on {LISTEN_ADDR}"));
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let _ = self.handle(stream);
                }
                Err(e) => log(&format!("sapd: accept error: {e}")),
            }
        }
        Ok(())
    }

    fn handle(&self, mut stream: TcpStream) -> crate::Result<()> {
        stream.set_read_timeout(Some(std::time::Duration::from_secs(35)))?;
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        // Read until the headers end; then the Content-Length body.
        let header_end = loop {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            request.extend_from_slice(&buf[..n]);
            if let Some(pos) = find_header_end(&request) {
                break pos;
            }
            if request.len() > 1 << 20 {
                return self.respond(&mut stream, 431, b"Request too large");
            }
        };

        let head = String::from_utf8_lossy(&request[..header_end]).into_owned();
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or("").to_string();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if content_length > MAX_BODY {
            return self.respond(&mut stream, 413, b"Body too large");
        }
        // Read the body (headers are followed by \r\n\r\n).
        let body_start = header_end + 4;
        while request.len() < body_start + content_length {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        let body = &request[body_start..(body_start + content_length).min(request.len())];

        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();

        match (method.as_str(), path.as_str()) {
            ("POST", "/sign") => match self.sign(body) {
                Ok(sig) => {
                    log(&format!("sign({} bytes) -> signature {} bytes", body.len(), sig.len()));
                    self.respond_bytes(&mut stream, 200, "application/octet-stream", &sig)
                }
                Err(e) => {
                    log(&format!("sign({} bytes) failed: {e:#}", body.len()));
                    self.respond(&mut stream, 500, format!("{e:#}").as_bytes())
                }
            },
            ("GET", "/healthz") => self.respond(&mut stream, 200, b"ok\n"),
            _ => self.respond(&mut stream, 404, b"not found"),
        }
    }

    fn respond(&self, stream: &mut TcpStream, status: u16, body: &[u8]) -> crate::Result<()> {
        self.respond_bytes(stream, status, "text/plain", body)
    }

    fn respond_bytes(&self, stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> crate::Result<()> {
        let reason = match status {
            200 => "OK",
            404 => "Not Found",
            413 => "Payload Too Large",
            431 => "Request Header Fields Too Large",
            500 => "Internal Server Error",
            _ => "Error",
        };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(body)?;
        stream.flush()?;
        Ok(())
    }
}

fn find_header_end(request: &[u8]) -> Option<usize> {
    request.windows(4).position(|w| w == b"\r\n\r\n")
}

/// The one log line format the boot evidence greps for.
pub fn log(line: &str) {
    eprintln!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_end_found() {
        let req = b"POST /sign HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc";
        assert_eq!(find_header_end(req), Some(38));
        assert_eq!(find_header_end(b"no end here"), None);
    }

    #[test]
    fn loopback_constant() {
        assert!(LISTEN_ADDR.starts_with("127.0.0.1:"));
    }
}
