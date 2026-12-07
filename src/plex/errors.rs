//! Error helpers: typed error contexts, retry of idempotent requests on stale pooled
//! connections, and short user-facing messages ([`user_message`]).
use super::HttpStatusError;
use std::time::Duration;

/// An error with a message meant for the user (e.g. "Wrong email/username or password").
/// Added as context on top of the technical error, which stays in the chain.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct FriendlyError(pub String);

/// Context of a failed network request: which host/server, what request.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{what} on {server} failed")]
pub struct RequestError {
    /// Server name (or "plex.tv").
    pub server: String,
    pub what: String,
}

/// No connection of a server answered (`Plex::connect`).
#[derive(Debug, Clone, thiserror::Error)]
#[error("server {server} unreachable ({details})")]
pub struct UnreachableError {
    pub server: String,
    pub details: String,
}

/// Wrap a transport error (no URL in the message) with the request context.
pub(crate) fn request_error(e: reqwest::Error, server: &str, what: &str) -> anyhow::Error {
    anyhow::Error::new(e.without_url()).context(RequestError {
        server: server.to_string(),
        what: what.to_string(),
    })
}

/// True for errors caused by a pooled keep-alive connection the peer already closed
/// ("connection closed before message completed", resets, aborted, broken pipe).
/// Such requests never reached the application, so idempotent ones can be retried.
pub fn is_stale_connection_error(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            if matches!(
                io.kind(),
                ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof
            ) {
                return true;
            }
        }
        let s = err.to_string().to_ascii_lowercase();
        if s.contains("connection closed before message completed")
            || s.contains("incompletemessage")
            || s.contains("incomplete message")
            || s.contains("connection reset")
            || s.contains("connection was reset")
            || s.contains("connection aborted")
            || s.contains("was aborted by the software")
            || s.contains("forcibly closed")
            || s.contains("broken pipe")
            || s.contains("os error 10053")
            || s.contains("os error 10054")
        {
            return true;
        }
        cur = err.source();
    }
    false
}

/// Delay before retry `n` (1-based).
fn retry_delay(n: u32) -> Duration {
    Duration::from_millis(if n <= 1 { 250 } else { 750 })
}

/// Send a request, retrying up to `retries` times (max 2) on stale-connection errors.
/// Use `retries = 0` for non-idempotent requests (POST/PUT/scrobble).
pub(crate) async fn send_retry(
    rb: reqwest::RequestBuilder,
    retries: u32,
) -> reqwest::Result<reqwest::Response> {
    let retries = retries.min(2);
    let mut attempt = 0;
    loop {
        // Last attempt (or a non-clonable streaming body): send the original.
        let Some(this) = (attempt < retries).then(|| rb.try_clone()).flatten() else {
            return rb.send().await;
        };
        match this.send().await {
            Err(e) if is_stale_connection_error(&e) => {
                attempt += 1;
                tracing::debug!(
                    "retrying request after stale connection ({attempt}): {}",
                    e.without_url()
                );
                tokio::time::sleep(retry_delay(attempt)).await;
            }
            other => return other,
        }
    }
}

/// Run an idempotent async operation (request + body read), retrying up to `retries`
/// times when it fails with a stale-connection error.
pub(crate) async fn with_retry<T, F, Fut>(retries: u32, mut f: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let retries = retries.min(2);
    let mut attempt = 0;
    loop {
        match f().await {
            Err(e) if attempt < retries && e.chain().any(is_stale_connection_error) => {
                attempt += 1;
                tracing::debug!("retrying after stale connection ({attempt}): {e:#}");
                tokio::time::sleep(retry_delay(attempt)).await;
            }
            // Transient server-side errors (busy PMS, relay hiccup): retry idempotent requests too,
            // with a slightly longer pause.
            Err(e) if attempt < retries && matches!(crate::plex::http_status(&e), Some(502 | 503 | 504)) => {
                attempt += 1;
                tracing::debug!("retrying after transient server error ({attempt}): {e:#}");
                tokio::time::sleep(retry_delay(attempt) * 3).await;
            }
            other => return other,
        }
    }
}

fn reqwest_in_chain(e: &anyhow::Error) -> Option<&reqwest::Error> {
    e.chain().find_map(|c| c.downcast_ref::<reqwest::Error>())
}

fn is_timeout(e: &anyhow::Error) -> bool {
    reqwest_in_chain(e).is_some_and(|r| r.is_timeout())
        || e.chain().any(|c| {
            c.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
                || c.is::<tokio::time::error::Elapsed>()
        })
}

/// Short, friendly text for an error, suitable for showing in the UI.
pub fn user_message(err: &anyhow::Error) -> String {
    if let Some(f) = err.downcast_ref::<FriendlyError>() {
        return f.0.clone();
    }
    let server = err
        .downcast_ref::<UnreachableError>()
        .map(|u| u.server.clone())
        .or_else(|| err.downcast_ref::<RequestError>().map(|r| r.server.clone()));
    if let Some(u) = err.downcast_ref::<UnreachableError>() {
        return format!("Couldn't reach {}", u.server);
    }
    if let Some(h) = err
        .chain()
        .find_map(|c| c.downcast_ref::<HttpStatusError>())
    {
        return match h.status {
            401 => "Plex sign-in expired — sign in again".to_string(),
            403 => "Access denied by the Plex server".to_string(),
            404 => "Not found on the server".to_string(),
            416 => "The file on the server has changed".to_string(),
            429 => "Too many requests to Plex — try again in a minute".to_string(),
            500..=599 => match &server {
                Some(s) => format!("{s} had a problem (HTTP {})", h.status),
                None => format!("The Plex server had a problem (HTTP {})", h.status),
            },
            s => format!("Plex request failed (HTTP {s})"),
        };
    }
    if is_timeout(err) {
        return match &server {
            Some(s) => format!("Timed out talking to {s}"),
            None => "Timed out".to_string(),
        };
    }
    if reqwest_in_chain(err).is_some() || err.chain().any(|c| c.is::<std::io::Error>()) {
        return match &server {
            Some(s) => format!("Couldn't reach {s}"),
            None => "Network error — check your connection".to_string(),
        };
    }
    let top = err.to_string();
    if top.contains("not signed in") {
        return "Not signed in to Plex".to_string();
    }
    let mut chars = top.chars();
    let mut s: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        s.push('…');
    }
    if let Some(first) = s.get(..1) {
        s = first.to_uppercase() + &s[1..];
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, Context};

    #[test]
    fn stale_detection() {
        let io = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "x");
        assert!(is_stale_connection_error(&io));
        let e =
            anyhow!("hyper::Error(IncompleteMessage): connection closed before message completed");
        assert!(e.chain().any(is_stale_connection_error));
        let refused = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused");
        assert!(!is_stale_connection_error(&refused));
    }

    #[test]
    fn messages() {
        let http = |status| {
            anyhow::Error::new(HttpStatusError {
                status,
                what: "GET /x".into(),
                message: None,
            })
        };
        assert_eq!(
            user_message(&http(404).context("details")),
            "Not found on the server"
        );
        assert_eq!(
            user_message(&http(401)),
            "Plex sign-in expired — sign in again"
        );
        let f = http(401)
            .context(FriendlyError("Wrong email/username or password".into()))
            .context("outer");
        assert_eq!(user_message(&f), "Wrong email/username or password");
        let u = anyhow::Error::new(UnreachableError {
            server: "vm".into(),
            details: "x".into(),
        })
        .context("sync");
        assert_eq!(user_message(&u), "Couldn't reach vm");
        let io = anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::TimedOut, "t"))
            .context(RequestError {
                server: "Plextreme".into(),
                what: "GET /a".into(),
            });
        assert_eq!(user_message(&io), "Timed out talking to Plextreme");
        let io = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "r",
        ))
        .context(RequestError {
            server: "Plextreme".into(),
            what: "GET /a".into(),
        });
        assert_eq!(user_message(&io), "Couldn't reach Plextreme");
        assert_eq!(
            user_message(&anyhow!("not signed in to Plex")),
            "Not signed in to Plex"
        );
        assert_eq!(user_message(&anyhow!("something odd")), "Something odd");
        let r: anyhow::Result<()> = Err(anyhow!("x"));
        assert!(r.context("y").is_err());
    }

    #[tokio::test]
    async fn with_retry_retries_stale_only() {
        let mut n = 0;
        let r: anyhow::Result<u32> = with_retry(2, || {
            n += 1;
            let k = n;
            async move {
                if k < 3 {
                    Err(anyhow!("connection closed before message completed"))
                } else {
                    Ok(k)
                }
            }
        })
        .await;
        assert_eq!(r.unwrap(), 3);
        let mut n = 0;
        let r: anyhow::Result<()> = with_retry(2, || {
            n += 1;
            async { Err(anyhow!("HTTP 500")) }
        })
        .await;
        assert!(r.is_err());
        assert_eq!(n, 1);
    }
}
