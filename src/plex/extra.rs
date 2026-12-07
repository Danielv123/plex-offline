//! Additional `ServerConn` methods (kept separate from server.rs to avoid edit conflicts).
use super::*;
use reqwest::Method;

/// Request with standard headers + this server's token.
fn conn_req(c: &ServerConn, method: Method, path: &str) -> reqwest::RequestBuilder {
    plex_headers(
        c.http.request(method, c.url(path)),
        &c.client_id,
        Some(c.token.as_str()),
    )
    .timeout(META_TIMEOUT)
}

async fn conn_send(c: &ServerConn, rb: reqwest::RequestBuilder, what: String) -> Result<()> {
    let resp = rb.send().await.map_err(|e| {
        anyhow!(e.without_url()).context(format!("{what} on {} failed", c.server_name))
    })?;
    check_status(resp, &what).await.map(|_| ())
}

/// `/library/parts/249392/1575855587/file.mkv` -> 249392
#[allow(dead_code)]
pub fn part_id_from_key(part_key: &str) -> Option<i64> {
    part_key
        .strip_prefix("/library/parts/")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

impl ServerConn {
    /// Select a subtitle stream for a part (`None` = subtitles off), for all parts of the item.
    /// `PUT /library/parts/{part_id}?subtitleStreamID=<id|0>&allParts=1`
    pub async fn set_selected_subtitle(&self, part_id: i64, stream_id: Option<i64>) -> Result<()> {
        let path = format!("/library/parts/{part_id}");
        let rb = conn_req(self, Method::PUT, &path).query(&[
            ("subtitleStreamID", stream_id.unwrap_or(0).to_string()),
            ("allParts", "1".to_string()),
        ]);
        conn_send(self, rb, format!("PUT {path}")).await
    }

    /// Only the `PUT /library/metadata/{rk}/subtitles?key=...` that makes the server fetch a
    /// search result and attach + select it as a sidecar. Unlike `select_subtitle` it does not
    /// look for the resulting stream: callers diff the part's stream ids themselves.
    /// Search-result keys are not downloadable without this (verified: GET on the candidate
    /// key / sourceKey / variants all 404).
    pub async fn attach_subtitle_candidate(
        &self,
        rating_key: &str,
        cand: &SubtitleCandidate,
    ) -> Result<()> {
        let b = |x: bool| if x { "1" } else { "0" }.to_string();
        let mut q: Vec<(&str, String)> = vec![
            ("key", cand.key.clone()),
            ("hearingImpaired", b(cand.hearing_impaired)),
            ("forced", b(cand.forced)),
        ];
        if let Some(c) = &cand.codec {
            q.push(("codec", c.clone()));
        }
        if let Some(l) = &cand.language_code {
            q.push(("language", l.clone()));
        }
        if let Some(p) = &cand.provider {
            q.push(("providerTitle", p.clone()));
        }
        let path = format!("/library/metadata/{rating_key}/subtitles");
        let rb = conn_req(self, Method::PUT, &path)
            .query(&q)
            .timeout(std::time::Duration::from_secs(90));
        conn_send(self, rb, format!("PUT {path}")).await
    }

    /// Remove an external (sidecar) stream from the server: `DELETE /library/streams/{id}`.
    pub async fn delete_stream(&self, stream_id: i64) -> Result<()> {
        let path = format!("/library/streams/{stream_id}");
        conn_send(
            self,
            conn_req(self, Method::DELETE, &path),
            format!("DELETE {path}"),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_ids() {
        assert_eq!(
            part_id_from_key("/library/parts/249392/1575855587/file.mkv"),
            Some(249392)
        );
        assert_eq!(part_id_from_key("/library/parts/7/file.mp4"), Some(7));
        assert_eq!(part_id_from_key("/library/streams/7"), None);
    }
}
