//! Throughput-based route selection: which of a server's connection URIs moves bytes fastest.
//!
//! Plex reports several URIs per server (local, public, relay). "Reachable" (identity probe)
//! is not "fast": a hairpinned local plex.direct address can answer instantly yet transfer at
//! a few KB/s. So before a transfer we fetch a short Range sample of the actual part from every
//! candidate in parallel and use the fastest.
use futures::StreamExt;
use reqwest::header::RANGE;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct RouteSample {
    pub base: String,
    /// Measured bytes per second (None = failed).
    pub bps: Option<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct BenchConfig {
    /// Stop reading a sample after this many bytes...
    pub sample_bytes: u64,
    /// ...or after this long since the first response byte.
    pub max_time: Duration,
    /// Budget for connecting + response headers.
    pub connect_budget: Duration,
    /// Minimum time between re-benchmarks of one server after soft failures.
    pub min_rebench_interval: Duration,
    /// How long a route that failed is left out of benchmarks.
    pub bad_route_ttl: Duration,
}

impl Default for BenchConfig {
    fn default() -> Self {
        BenchConfig {
            sample_bytes: 1536 * 1024,
            max_time: Duration::from_secs(2),
            connect_budget: Duration::from_secs(4),
            min_rebench_interval: Duration::from_secs(120),
            bad_route_ttl: Duration::from_secs(10 * 60),
        }
    }
}

/// `{base}{part_key}?download=1`
pub fn part_url(base: &str, part_key: &str) -> String {
    let sep = if part_key.contains('?') { '&' } else { '?' };
    format!(
        "{}{}{}download=1",
        base.trim_end_matches('/'),
        part_key,
        sep
    )
}

/// Host part of a URI for logs (no path/query, so never a token).
pub fn host_of(base: &str) -> String {
    let rest = base.split("://").nth(1).unwrap_or(base);
    let host = rest.split('/').next().unwrap_or(rest);
    // Shorten long plex.direct names: "192-168-1-2.<hash>.plex.direct:32400" -> "192-168-1-2…:32400"
    match (host.split('.').next(), host.rsplit(':').next()) {
        (Some(first), Some(port)) if host.contains(".plex.direct") => {
            format!("{first}.plex.direct:{port}")
        }
        _ => host.to_string(),
    }
}

async fn measure(
    http: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    offset: u64,
    cfg: &BenchConfig,
) -> Result<u64, String> {
    let mut req = http.get(url);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req = req.header(
        RANGE,
        format!("bytes={}-{}", offset, offset + cfg.sample_bytes - 1),
    );
    let resp = tokio::time::timeout(cfg.connect_budget, req.send())
        .await
        .map_err(|_| "no response".to_string())?
        .map_err(|e| {
            if e.is_connect() {
                "connect failed".to_string()
            } else {
                format!("request failed: {e}")
            }
        })?;
    let status = resp.status().as_u16();
    if status != 206 && status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let t1 = Instant::now();
    let deadline = tokio::time::Instant::from_std(t1 + cfg.max_time);
    let mut got = 0u64;
    let mut stream = resp.bytes_stream();
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Err(_) | Ok(None) => break,
            Ok(Some(Ok(c))) => {
                got += c.len() as u64;
                if got >= cfg.sample_bytes {
                    break;
                }
            }
            Ok(Some(Err(e))) => {
                if got == 0 {
                    return Err(format!("connection lost: {e}"));
                }
                break;
            }
        }
    }
    if got == 0 {
        return Err("no data".into());
    }
    let secs = t1.elapsed().as_secs_f64().max(0.001);
    Ok((got as f64 / secs) as u64)
}

/// Measure every base URL in parallel (same part, same Range sample).
pub async fn benchmark(
    http: &reqwest::Client,
    bases: &[String],
    part_key: &str,
    headers: &[(String, String)],
    offset: u64,
    cfg: &BenchConfig,
) -> Vec<RouteSample> {
    let futs = bases.iter().map(|b| async move {
        let r = measure(http, &part_url(b, part_key), headers, offset, cfg).await;
        RouteSample {
            base: b.clone(),
            bps: r.as_ref().ok().copied(),
            error: r.err(),
        }
    });
    futures::future::join_all(futs).await
}

/// Fastest successful sample.
pub fn best(samples: &[RouteSample]) -> Option<&RouteSample> {
    samples
        .iter()
        .filter(|s| s.bps.is_some())
        .max_by_key(|s| s.bps.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_route_helpers() {
        assert_eq!(
            part_url("http://h:1/", "/library/parts/1/2/f.mkv"),
            "http://h:1/library/parts/1/2/f.mkv?download=1"
        );
        assert_eq!(part_url("http://h", "/x?a=1"), "http://h/x?a=1&download=1");
        assert_eq!(
            host_of("https://51-175-62-26.abcdef0123.plex.direct:32400"),
            "51-175-62-26.plex.direct:32400"
        );
        assert_eq!(
            host_of("http://127.0.0.1:5000/x?X-Plex-Token=t"),
            "127.0.0.1:5000"
        );
        let s = vec![
            RouteSample {
                base: "a".into(),
                bps: Some(10),
                error: None,
            },
            RouteSample {
                base: "b".into(),
                bps: None,
                error: Some("x".into()),
            },
            RouteSample {
                base: "c".into(),
                bps: Some(30),
                error: None,
            },
        ];
        assert_eq!(best(&s).unwrap().base, "c");
    }
}
