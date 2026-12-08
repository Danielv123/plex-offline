//! Per-launch API secret.
//!
//! Every request must carry the cookie `po_s_<port>=<secret>`. The secret is 256 random bits
//! made once per process and never written anywhere. A UI window gets the cookie by opening a
//! bootstrap URL `http://127.0.0.1:<port>/?k=<code>`: the code is random, works once and
//! expires after [`CODE_TTL`]. Only code inside this process can mint codes
//! ([`super::bootstrap_url`]), so another local process (another Android app, another Windows
//! user, a sandboxed program) that finds the port gets only the landing page and 401s.
//!
//! The cookie name carries the port because browsers scope cookies by host, not by port: two
//! instances on 127.0.0.1 would otherwise overwrite each other's cookie.
use rand::RngCore;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a bootstrap code stays valid.
pub const CODE_TTL: Duration = Duration::from_secs(60);
/// Unused codes kept at most (older ones are dropped first).
const MAX_CODES: usize = 32;
/// Debug builds only: use this value as the secret (test harnesses, see tools/chaos).
pub const DEV_SECRET_ENV: &str = "PLEX_OFFLINE_DEV_API_SECRET";
/// Debug builds only: the same, read from this file in the data dir (for harnesses that
/// cannot set environment variables, e.g. an Android debug build driven over adb).
pub const DEV_SECRET_FILE: &str = "dev-api-secret.txt";

pub struct Auth {
    port: u16,
    secret: String,
    codes: Mutex<HashMap<String, Instant>>,
    last_show: Mutex<Option<Instant>>,
}

fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Constant-time comparison (no early exit on the first differing byte).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Auth {
    /// A fresh random secret. Debug builds only: [`DEV_SECRET_ENV`], else the file
    /// [`DEV_SECRET_FILE`] in `data_dir`, if it holds 32+ characters `[A-Za-z0-9-]`. Release
    /// builds never read either.
    pub fn new(port: u16, data_dir: &std::path::Path) -> Self {
        #[cfg(debug_assertions)]
        {
            let dev = std::env::var(DEV_SECRET_ENV).ok().or_else(|| {
                std::fs::read_to_string(data_dir.join(DEV_SECRET_FILE))
                    .ok()
                    .map(|s| s.trim().to_string())
            });
            if let Some(s) = dev {
                if s.len() >= 32 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    tracing::warn!("debug build: using the developer API secret");
                    return Self::with_secret(port, &s);
                }
                tracing::warn!("developer API secret ignored: needs 32+ characters [A-Za-z0-9-]");
            }
        }
        let _ = data_dir;
        Self::with_secret(port, &random_hex(32))
    }

    pub fn with_secret(port: u16, secret: &str) -> Self {
        Auth {
            port,
            secret: secret.to_string(),
            codes: Mutex::new(HashMap::new()),
            last_show: Mutex::new(None),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn cookie_name(&self) -> String {
        format!("po_s_{}", self.port)
    }

    /// `Set-Cookie` value. No Max-Age: a session cookie, kept until the browser restarts
    /// (the tray/app can always mint a new link).
    pub fn set_cookie(&self) -> String {
        format!(
            "{}={}; HttpOnly; SameSite=Strict; Path=/",
            self.cookie_name(),
            self.secret
        )
    }

    /// Does the request's `Cookie` header carry our secret?
    pub fn cookie_ok(&self, headers: &axum::http::HeaderMap) -> bool {
        let name = self.cookie_name();
        let mut ok = false;
        for v in headers.get_all(axum::http::header::COOKIE) {
            let Ok(v) = v.to_str() else { continue };
            for part in v.split(';') {
                if let Some((k, val)) = part.trim().split_once('=') {
                    if k == name {
                        ok |= ct_eq(val.as_bytes(), self.secret.as_bytes());
                    }
                }
            }
        }
        ok
    }

    /// Mint a single-use code valid for [`CODE_TTL`].
    pub fn issue_code(&self) -> String {
        let code = random_hex(16);
        let now = Instant::now();
        let mut m = self.codes.lock().unwrap();
        m.retain(|_, exp| *exp > now);
        while m.len() >= MAX_CODES {
            let oldest = m.iter().min_by_key(|(_, e)| **e).map(|(k, _)| k.clone());
            match oldest {
                Some(k) => m.remove(&k),
                None => break,
            };
        }
        m.insert(code.clone(), now + CODE_TTL);
        code
    }

    /// Validate and consume a code (true once, and only before it expires).
    pub fn take_code(&self, code: &str) -> bool {
        let mut m = self.codes.lock().unwrap();
        // Find by constant-time comparison rather than a hash lookup keyed on attacker input.
        let hit = m
            .keys()
            .find(|k| ct_eq(k.as_bytes(), code.as_bytes()))
            .cloned();
        match hit.and_then(|k| m.remove(&k)) {
            Some(exp) => exp > Instant::now(),
            None => false,
        }
    }

    #[cfg(test)]
    pub fn secret(&self) -> &str {
        &self.secret
    }

    #[cfg(test)]
    pub fn expire_codes(&self) {
        let past = Instant::now() - Duration::from_secs(1);
        for e in self.codes.lock().unwrap().values_mut() {
            *e = past;
        }
    }

    /// Rate limit for the unauthenticated "show the UI" request (one per 2 s), so a local
    /// process cannot flood the desktop with browser windows.
    pub fn show_allowed(&self) -> bool {
        let mut last = self.last_show.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    pub fn bootstrap_url(&self) -> String {
        format!("http://127.0.0.1:{}/?k={}", self.port, self.issue_code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_is_random_and_256_bit() {
        let a = Auth::with_secret(1, &random_hex(32));
        let b = Auth::with_secret(1, &random_hex(32));
        assert_eq!(a.secret.len(), 64);
        assert_ne!(a.secret, b.secret);
    }

    #[test]
    fn codes_are_single_use_and_expire() {
        let a = Auth::with_secret(5, "x");
        let c = a.issue_code();
        assert!(!a.take_code("nope"));
        assert!(a.take_code(&c));
        assert!(!a.take_code(&c));
        let c = a.issue_code();
        a.expire_codes();
        assert!(!a.take_code(&c));
        for _ in 0..100 {
            a.issue_code();
        }
        assert!(a.codes.lock().unwrap().len() <= MAX_CODES);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn dev_secret_file_in_debug_builds() {
        if std::env::var_os(DEV_SECRET_ENV).is_some() {
            return; // the environment variable wins
        }
        let d = tempfile::tempdir().unwrap();
        assert_eq!(Auth::new(1, d.path()).secret.len(), 64);
        std::fs::write(d.path().join(DEV_SECRET_FILE), "short").unwrap();
        assert_ne!(Auth::new(1, d.path()).secret, "short");
        let dev = "harness-0123456789-0123456789-0123456789";
        std::fs::write(d.path().join(DEV_SECRET_FILE), format!("{dev}\r\n")).unwrap();
        assert_eq!(Auth::new(1, d.path()).secret, dev);
    }

    #[test]
    fn cookie_parsing() {
        let a = Auth::with_secret(7, "s3cret");
        let mut h = axum::http::HeaderMap::new();
        assert!(!a.cookie_ok(&h));
        h.insert("cookie", "po_s_8=s3cret; po_s_7=wrong".parse().unwrap());
        assert!(!a.cookie_ok(&h));
        h.insert("cookie", "a=b; po_s_7=s3cret".parse().unwrap());
        assert!(a.cookie_ok(&h));
        h.insert("cookie", "po_s_7=s3cret2".parse().unwrap());
        assert!(!a.cookie_ok(&h));
        assert!(a
            .set_cookie()
            .starts_with("po_s_7=s3cret; HttpOnly; SameSite=Strict; Path=/"));
    }
}
