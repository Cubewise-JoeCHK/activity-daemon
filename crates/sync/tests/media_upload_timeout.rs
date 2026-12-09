//! Media upload timeout behaviour (issue #78): a media PUT that hits its
//! whole-request timeout (or fails for any other reason) is skipped for the
//! round - the file stays local, the row stays unsynced, and the rest of
//! the batch still flows. The upload is retried in a later round, with one
//! attempt per pending row per round (no tight loop). Delete-on-ack is
//! asserted for kind `video`: only a sha256-verified PUT plus an accepted
//! index row deletes the local MP4 (sync contract v2, issue #40, ADR rev 12
//! amendment). The real-client timeout scaling itself is proven against
//! loopback fake hubs in `crates/sync/src/http.rs`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use activity_core::{Db, EventEnvelope};
use activity_sync::{sync_once, HttpClient, HttpError, SyncSettings};
use sha2::{Digest, Sha256};

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Self-cleaning temp directory; children live under it.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock before epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("activity-sync-media-timeout-{tag}-{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Fake forwarder client: media PUTs fail with `put_error` when set
/// (otherwise they ack like a sync-v2 hub, echoing the received bytes'
/// checksum); the event POST accepts everything in the batch.
struct FakeClient {
    calls: Mutex<Vec<String>>,
    put_error: Mutex<Option<HttpError>>,
    last_post_body: Mutex<Option<serde_json::Value>>,
}

impl FakeClient {
    fn ok() -> FakeClient {
        FakeClient {
            calls: Mutex::new(Vec::new()),
            put_error: Mutex::new(None),
            last_post_body: Mutex::new(None),
        }
    }

    /// Every media PUT fails the way a whole-request timeout does: no HTTP
    /// status, the transfer just dies (issue #78).
    fn with_every_put_timed_out() -> FakeClient {
        let client = FakeClient::ok();
        *client.put_error.lock().expect("lock") = Some(HttpError::transport(
            "whole-request media timeout reached before the hub responded",
        ));
        client
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("lock").clone()
    }

    fn posted_event_count(&self) -> usize {
        self.last_post_body
            .lock()
            .expect("lock")
            .as_ref()
            .map(|b| b["events"].as_array().expect("events").len())
            .unwrap_or(0)
    }
}

impl HttpClient for FakeClient {
    fn post_events(&self, url: &str, body: &serde_json::Value) -> Result<String, HttpError> {
        self.calls.lock().expect("lock").push(format!("post {url}"));
        let accepted = body["events"].as_array().map(Vec::len).unwrap_or(0);
        *self.last_post_body.lock().expect("lock") = Some(body.clone());
        Ok(format!("{{\"accepted\":{accepted},\"rejected\":[]}}"))
    }

    fn put_media(
        &self,
        url: &str,
        sha256_hex: &str,
        mut reader: Box<dyn Read + '_>,
    ) -> Result<String, HttpError> {
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .map_err(|e| HttpError::transport(e.to_string()))?;
        self.calls
            .lock()
            .expect("lock")
            .push(format!("put {url} {sha256_hex}"));
        if let Some(err) = self.put_error.lock().expect("lock").clone() {
            return Err(err);
        }
        Ok(serde_json::json!({
            "stored": "media/video",
            "bytes": bytes.len(),
            "sha256": to_hex(&Sha256::digest(&bytes)),
        })
        .to_string())
    }
}

fn insert_plain(db: &Db) {
    db.insert_event(
        &EventEnvelope {
            bucket: "window-watcher".to_string(),
            timestamp: "2026-11-04T09:14:32+08:00".to_string(),
            duration_s: 1.0,
            data: serde_json::json!({ "marker": "a" }),
        },
        "laptop",
    )
    .expect("insert plain event");
}

/// One unsynced video index row plus its on-disk MP4; returns the file path.
fn seed_video(db: &Db, data_dir: &Path, filename: &str) -> PathBuf {
    let rel = format!("media/video/2026/12/05/{filename}");
    let file = data_dir.join(&rel);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&file, format!("mp4-bytes-of-{filename}")).expect("write mp4");
    let bytes = std::fs::read(&file).expect("read back");
    db.insert_media_index(
        "video",
        &rel,
        bytes.len() as u64,
        "aa16bb16cc16dd16",
        "watcher-audio",
        "laptop",
    )
    .expect("insert video index");
    file
}

#[test]
fn timed_out_upload_is_skipped_for_the_round_and_the_batch_still_proceeds() {
    let dir = TempDir::new("skip");
    let db = Db::open_in_memory().expect("db");
    insert_plain(&db);
    let mp4 = seed_video(&db, &dir.0, "standup.mp4");
    assert_eq!(db.unsynced_count().expect("count"), 2);

    let settings = SyncSettings::new("http://hub:8080", "laptop");
    let client = FakeClient::with_every_put_timed_out();
    let stats = sync_once(&client, &settings, &db, &dir.0)
        .expect("a timed-out upload must not abort the round");

    // the PUT was attempted (and timed out), yet the batch still went out -
    // with exactly the plain event, unblocked by the stuck file
    let calls = client.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls[0].starts_with("put http://hub:8080/ingest/media/video/2026-12-05/standup.mp4"),
        "{calls:?}"
    );
    assert!(calls[1].starts_with("post http://hub:8080/ingest/events"));
    assert_eq!(
        client.posted_event_count(),
        1,
        "only the plain event rides the batch"
    );
    assert_eq!(stats.uploaded_files, 0);
    assert_eq!(
        stats.accepted, 1,
        "the plain event is delivered in the same round"
    );
    assert!(mp4.exists(), "a timed-out upload keeps the file locally");
    assert_eq!(
        db.unsynced_count().expect("count"),
        1,
        "the media row stays unsynced"
    );

    // a later round with a healthy hub delivers the skipped row
    let retry = FakeClient::ok();
    let stats = sync_once(&retry, &settings, &db, &dir.0).expect("retry round");
    assert_eq!(retry.calls().len(), 2, "{:?}", retry.calls());
    assert_eq!(stats.uploaded_files, 1);
    assert_eq!(stats.accepted, 1, "the media row is accepted on retry");
    assert_eq!(db.unsynced_count().expect("count"), 0);
    assert!(
        !mp4.exists(),
        "verified upload + accepted row deletes the file on the retry"
    );
}

#[test]
fn one_round_makes_one_put_attempt_per_pending_media_row() {
    let dir = TempDir::new("bounded");
    let db = Db::open_in_memory().expect("db");
    let first = seed_video(&db, &dir.0, "a-meeting.mp4");
    let second = seed_video(&db, &dir.0, "b-meeting.mp4");
    assert_eq!(db.unsynced_count().expect("count"), 2);

    let client = FakeClient::with_every_put_timed_out();
    let settings = SyncSettings::new("http://hub:8080", "laptop");
    let stats = sync_once(&client, &settings, &db, &dir.0)
        .expect("a round of failed uploads still completes");

    // exactly one timed-out PUT per pending row: no in-round retry loop,
    // and with nothing delivered there is no batch POST either
    let calls = client.calls();
    let puts = calls.iter().filter(|c| c.starts_with("put")).count();
    assert_eq!(puts, 2, "one attempt per pending row per round: {calls:?}");
    assert!(
        calls.iter().all(|c| c.starts_with("put")),
        "nothing to post when every upload failed: {calls:?}"
    );
    assert_eq!(stats.uploaded_files, 0);
    assert!(first.exists() && second.exists(), "both files kept");
    assert_eq!(
        db.unsynced_count().expect("count"),
        2,
        "nothing marked synced"
    );
}

#[test]
fn verified_video_upload_with_accepted_batch_deletes_the_local_mp4() {
    let dir = TempDir::new("videoack");
    let db = Db::open_in_memory().expect("db");
    insert_plain(&db);
    let mp4 = seed_video(&db, &dir.0, "meet-video.mp4");
    assert_eq!(db.unsynced_count().expect("count"), 2);

    let client = FakeClient::ok();
    let settings = SyncSettings::new("http://hub:8080", "laptop");
    let stats = sync_once(&client, &settings, &db, &dir.0).expect("sync round");

    // sha256-verified PUT first, index-row batch second
    let calls = client.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls[0].starts_with("put http://hub:8080/ingest/media/video/2026-12-05/meet-video.mp4"),
        "{calls:?}"
    );
    let put_sha = calls[0].split_whitespace().last().expect("put sha");
    assert_eq!(
        put_sha.len(),
        64,
        "the PUT must carry the sha256: {calls:?}"
    );
    assert!(calls[1].starts_with("post http://hub:8080/ingest/events"));
    assert_eq!(stats.uploaded_files, 1, "the upload must be verified");
    assert_eq!(stats.accepted, 2, "plain event + video index row");
    assert_eq!(db.unsynced_count().expect("count"), 0);

    // the contract itself: the local MP4 is gone only after the verified
    // ack AND the accepted index row
    assert!(
        !mp4.exists(),
        "sha256-verified upload + accepted video row must delete the local MP4"
    );
}
