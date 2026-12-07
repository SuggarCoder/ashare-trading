//! Where things live. Everything hangs off one folder: IF_HOME, or the current directory.
use std::path::PathBuf;

pub type R<T> = Result<T, Box<dyn std::error::Error>>;

pub fn root() -> PathBuf {
    match std::env::var("IF_HOME") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

/// a setting: the process environment first, then the .env file of the root folder
pub fn setting(key: &str) -> Option<String> {
    if let Ok(v) = std::env::var(key) {
        if !v.is_empty() {
            return Some(v);
        }
    }
    let text = std::fs::read_to_string(root().join(".env")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key && !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

pub fn data_dir() -> PathBuf {
    root().join("data")
}

pub fn live_db() -> PathBuf {
    setting("LIVE_DB").map(PathBuf::from).unwrap_or_else(|| data_dir().join("live.db"))
}

pub fn panel_db() -> PathBuf {
    setting("PANEL_DB").map(PathBuf::from).unwrap_or_else(|| data_dir().join("panel.db"))
}

pub fn web_dir() -> PathBuf {
    setting("IF_WEB").map(PathBuf::from).unwrap_or_else(|| root().join("www"))
}

pub fn seed_dir() -> PathBuf {
    root().join("seed")
}

pub fn port() -> u16 {
    setting("IF_PORT").and_then(|x| x.parse().ok()).unwrap_or(8088)
}

/// Console line for the daemon. A closed or full output (journal restarted, log disk full) must never stop the trading loop, so write errors are dropped.
pub fn say(msg: &str) {
    use std::io::Write;
    let out = std::io::stdout();
    let mut o = out.lock();
    let _ = writeln!(o, "{msg}");
    let _ = o.flush();
}
