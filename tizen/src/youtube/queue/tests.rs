use super::*;
use crate::tests::fixture;
use crate::youtube::media::{Resolved, serve};
use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use std::sync::{Mutex, atomic::Ordering};
use tokio::{net::TcpListener, sync::Notify, time::timeout};

const LEN: usize = 1024 * 1024 + 1234;
fn data() -> Vec<u8> {
    (0..LEN).map(|i| (i % 251) as u8).collect()
}

#[derive(Default)]
struct Origin {
    ranges: Mutex<Vec<(usize, usize)>>,
    gate: Option<Notify>,
    drop_once: std::sync::atomic::AtomicBool,
}

impl Origin {
    async fn start(self: Arc<Self>) -> Result<Track> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/clip.mp4", listener.local_addr()?);
        let route = Router::new().route(
            "/clip.mp4",
            get(move |headers: HeaderMap| self.video(headers)),
        );
        tokio::spawn(async move { axum::serve(listener, route).await.unwrap() });
        Ok(Track {
            url,
            format: "18".into(),
            agent: "".into(),
            size: Some(LEN as u64),
            ext: "mp4".into(),
        })
    }
    async fn video(self: Arc<Self>, headers: HeaderMap) -> Response {
        let range = headers[header::RANGE]
            .to_str()
            .unwrap()
            .strip_prefix("bytes=")
            .unwrap();
        let (from, to) = range.split_once('-').unwrap();
        let (from, to) = (from.parse::<usize>().unwrap(), to.parse::<usize>().unwrap());
        self.ranges.lock().unwrap().push((from, to));
        if to >= LEN || from > to {
            return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
        }
        let bytes = Bytes::from(data()).slice(from..=to);
        let body = async_stream::stream! {
            if bytes.len() > 8192 && self.drop_once.swap(false, Ordering::SeqCst) {
                yield Ok::<_,std::io::Error>(bytes.slice(..8192));
                sleep(Duration::from_millis(50)).await;
                yield Err(std::io::Error::other("Simulated disconnect"));
            } else if let Some(gate)=&self.gate && bytes.len()>8192 {
                yield Ok::<_,std::io::Error>(bytes.slice(..8192));
                gate.notified().await;
                yield Ok(bytes.slice(8192..));
            } else {
                yield Ok(bytes);
            }
        };
        Response::builder()
            .status(206)
            .header(header::CONTENT_RANGE, format!("bytes {from}-{to}/{LEN}"))
            .header(header::CONTENT_LENGTH, to - from + 1)
            .body(Body::from_stream(body))
            .unwrap()
    }
}

#[tokio::test]
async fn decoder_can_read_before_completion_and_seek_to_the_end() -> Result<()> {
    let (app, _, _root) = fixture()?;
    let origin = Arc::new(Origin {
        gate: Some(Notify::new()),
        ..Default::default()
    });
    let track = origin.clone().start().await?;
    let source = Resolved {
        id: "v12345678_A".into(),
        title: "Test".into(),
        duration: 90,
        tracks: vec![track],
    };
    let client = media::client()?;
    let stream = serve(app.clone(), client.clone(), source, 33440).await?;
    assert_eq!(stream.position, 33440);
    assert!(stream.uri.starts_with("http://127.0.0.1:"));
    let head = client.head(&stream.uri).send().await?;
    assert_eq!(head.headers()[header::CONTENT_LENGTH], LEN.to_string());
    let mut r = client.get(&stream.uri).send().await?;
    assert_eq!(r.status(), 200);
    let part = timeout(Duration::from_secs(10), r.chunk()).await??.unwrap();
    assert!(!part.is_empty() && part.len() <= 8192);
    assert_eq!(&part[..], &data()[..part.len()]);
    drop(r);
    let r = client
        .get(&stream.uri)
        .header(header::RANGE, "bytes=-200")
        .send()
        .await?;
    assert_eq!(r.status(), 206);
    assert_eq!(&r.bytes().await?[..], &data()[LEN - 200..]);
    assert_eq!(
        client
            .get(&stream.uri)
            .header(header::RANGE, "bytes=9999999-")
            .send()
            .await?
            .status(),
        416
    );
    let wrong = stream.uri.replace("watch.mp4", "unrelated.mp4");
    assert_eq!(client.get(wrong).send().await?.status(), 404);
    let uri = stream.uri.clone();
    drop(stream);
    sleep(Duration::from_millis(80)).await;
    assert!(reqwest::get(uri).await.is_err());
    Ok(())
}

#[tokio::test]
async fn streaming_retries_from_the_next_byte_after_a_disconnect() -> Result<()> {
    let (app, _, _root) = fixture()?;
    let origin = Arc::new(Origin::default());
    origin.drop_once.store(true, Ordering::SeqCst);
    let track = origin.clone().start().await?;
    let client = media::client()?;
    let stream = serve(
        app,
        client.clone(),
        Resolved {
            id: "v12345678_A".into(),
            title: "Test stream".into(),
            duration: 90,
            tracks: vec![track],
        },
        0,
    )
    .await?;
    let bytes = client.get(&stream.uri).send().await?.bytes().await?;
    assert_eq!(&bytes[..], data().as_slice());
    assert!(
        origin
            .ranges
            .lock()
            .unwrap()
            .iter()
            .any(|(first, _)| *first == 8192)
    );
    Ok(())
}

#[tokio::test]
async fn pause_flushes_the_partial_file_before_a_restarted_transfer() -> Result<()> {
    let (app, mounted, root) = fixture()?;
    mounted.store(true, Ordering::Release);
    enqueue(&app, &Clip::from_id("v12345678_A")?, 360)?;
    let job = list(&app.db)?.remove(0);
    let part = job.path(root.path(), "v.part")?;
    let origin = Arc::new(Origin {
        gate: Some(Notify::new()),
        ..Default::default()
    });
    let track = origin.clone().start().await?;
    let client = media::client()?;
    let cancel = CancellationToken::new();
    let pause = async {
        while length(&part).unwrap_or(0) < 8192 {
            sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
    };
    let saved = transfer(&app, &client, &job, &track, &part, 0, &cancel);
    let (result, _) = timeout(Duration::from_secs(10), async {
        tokio::join!(saved, pause)
    })
    .await?;
    assert!(result.is_err());
    assert_eq!(length(&part)?, 8192);
    assert_eq!(list(&app.db)?[0].bytes, 8192);
    origin.gate.as_ref().unwrap().notify_waiters();
    let origin = Arc::new(Origin::default());
    let track = origin.clone().start().await?;
    transfer(&app, &client, &job, &track, &part, 0, &app.shutdown).await?;
    assert_eq!(fs::read(&part)?, data());
    assert!(origin.ranges.lock().unwrap().contains(&(8192, LEN - 1)));
    Ok(())
}

#[test]
fn intermittent_errors_back_off_but_integrity_errors_require_attention() -> Result<()> {
    let (app, mounted, _root) = fixture()?;
    mounted.store(true, Ordering::Release);
    let clip = Clip::from_id("v12345678_A")?;
    enqueue(&app, &clip, 720)?;
    let db = &app.db;
    for i in 0..5 {
        let job = list(db)?.remove(0);
        assert_eq!(job.attempts, i);
        db.with(|c| c.execute("UPDATE tv_video_jobs SET state='active'", []))?;
        finish_attempt(db, &job, Some(Interrupted("Interrupted").into()))?;
        init(db)?;
        let job = list(db)?.remove(0);
        assert_eq!(job.waiting, i < 4);
        assert_eq!(job.state, if i < 4 { "queued" } else { "failed" });
    }
    pause(db, &clip.id, false)?;
    let job = list(db)?.remove(0);
    assert_eq!(job.attempts, 0);
    assert!(!job.waiting);
    db.with(|c| c.execute("UPDATE tv_video_jobs SET state='active'", []))?;
    finish_attempt(db, &job, Some(anyhow::anyhow!("Failed integrity check")))?;
    assert_eq!(list(db)?[0].state, "failed");
    Ok(())
}

#[tokio::test]
async fn resume_checks_bytes_and_never_overwrites_a_changed_source() -> Result<()> {
    let (app, mounted, root) = fixture()?;
    let disk = Drive {
        root: root.path().to_owned(),
        writable: true,
        free: None,
    };
    let disks = [disk.clone()];
    storage::select(&app.db, &disk.root, &disks)?;
    let clip = Clip::from_id("v12345678_A")?;
    assert!(enqueue(&app, &clip, 720).is_err());
    mounted.store(true, Ordering::Release);
    enqueue(&app, &clip, 720)?;
    assert!(enqueue(&app, &clip, 360).is_err());
    let other = tempfile::tempdir()?;
    let another = Drive {
        root: other.path().to_owned(),
        ..disk.clone()
    };
    assert!(storage::select(&app.db, other.path(), &[another]).is_err());
    let origin = Arc::new(Origin::default());
    let track = origin.clone().start().await?;
    let client = media::client()?;
    let job = list(&app.db)?.remove(0);
    pause(&app.db, &clip.id, true)?;
    assert_eq!(list(&app.db)?[0].state, "paused");
    pause(&app.db, &clip.id, false)?;
    let (_, folder) = directory(&app.db, &disks, true)?;
    let part = job.path(&folder, "v.part")?;
    fs::write(&part, vec![0x80; 15360])?;
    assert!(
        transfer(&app, &client, &job, &track, &part, 0, &app.shutdown)
            .await
            .is_err()
    );
    assert_eq!(fs::read(&part)?, vec![0x80; 15360]);
    fs::write(&part, &data()[..15360])?;
    transfer(&app, &client, &job, &track, &part, 0, &app.shutdown).await?;
    assert!(origin.ranges.lock().unwrap().contains(&(15360, LEN - 1)));
    assert_eq!(fs::read(&part)?, data());
    assert_eq!(list(&app.db)?[0].bytes, LEN as u64);
    app.db
        .with(|c| c.execute("UPDATE tv_video_jobs SET state='active'", []))?;
    init(&app.db)?;
    assert_eq!(list(&app.db)?[0].state, "queued");
    pause(&app.db, &clip.id, true)?;
    let job = &list(&app.db)?[0];
    let unrelated = folder.join("my-other-video.mp4");
    fs::write(&unrelated, "keep")?;
    job.remove(&app.db, &disks)?;
    assert!(!part.exists() && !has_jobs(&app.db)?);
    assert_eq!(fs::read(&unrelated)?, b"keep");
    Ok(())
}
