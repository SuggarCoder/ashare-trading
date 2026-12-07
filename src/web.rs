//! The status page over HTTP: one file, served by one thread of the daemon. Nothing else is reachable.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn spawn(web: PathBuf, port: u16) {
    std::thread::spawn(move || loop {
        match TcpListener::bind(("0.0.0.0", port)) {
            Ok(l) => {
                crate::conf::say(&format!("page served on port {port}"));
                for s in l.incoming().flatten() {
                    let _ = handle(s, &web);
                }
            }
            Err(e) => crate::conf::say(&format!("page port {port} unavailable ({e}), trying again in 60 s")),
        }
        std::thread::sleep(Duration::from_secs(60));
    });
}

fn handle(mut s: TcpStream, web: &Path) -> std::io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = [0u8; 4096];
    let mut n = 0;
    while n < buf.len() {
        let k = s.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..n]);
    let mut it = head.lines().next().unwrap_or("").split_whitespace();
    let (method, path) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
    let path = path.split('?').next().unwrap_or("");
    let (status, ctype, body): (&str, &str, Vec<u8>) = if method != "GET" && method != "HEAD" {
        ("405 Method Not Allowed", "text/plain", b"method not allowed".to_vec())
    } else if path == "/" || path == "/index.html" {
        match std::fs::read(web.join("index.html")) {
            Ok(b) => ("200 OK", "text/html; charset=utf-8", b),
            Err(_) => ("503 Service Unavailable", "text/plain", b"page not written yet".to_vec()),
        }
    } else {
        ("404 Not Found", "text/plain", b"not found".to_vec())
    };
    s.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len()).as_bytes())?;
    if method != "HEAD" {
        s.write_all(&body)?;
    }
    s.flush()
}
