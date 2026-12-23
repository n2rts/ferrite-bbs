//! The SMTP client's log, as one message's trail reads it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrite_store::{NewMessage, QueueKey, Store, StoreHandle};

/// Two outcomes that didn't stick the first time: one delivery changed
/// while in flight (the sysop rejected it), the other was recorded on the
/// retry. Each is logged once, and only the second says "recorded at last".
#[tokio::test]
async fn an_outcome_recorded_late_or_superseded_is_logged_once() {
    let mut db = Store::open_in_memory().unwrap();
    let mut keys = vec![];
    for changed in [true, false] {
        let id = db
            .transaction(|t| {
                let id = t.insert_message(&NewMessage {
                    origin: "test".into(),
                    raw: b"Subject: probe\r\n\r\nTest\r\n".to_vec(),
                    to_addr: Some("user@example.org".into()),
                    ..Default::default()
                })?;
                t.queue_delivery(id, "SMTP", None, false)?;
                Ok(id)
            })
            .unwrap();
        let key = QueueKey::new(id, "SMTP", None);
        db.claim_delivery(&key, i64::MAX).unwrap().unwrap();
        if changed {
            db.transaction(|t| t.set_delivery_state(&key, "rejected", None)).unwrap();
        }
        keys.push(key);
    }
    let store = StoreHandle::spawn(db);
    let client = ferrite_smtp::Client {
        store: store.clone(),
        hostname: "localhost".into(),
        // Nothing is sent: both are already delivered, waiting to be recorded.
        smarthost: Some("127.0.0.1:1".into()),
        give_up: Duration::from_secs(86400),
        unrecorded: Default::default(),
        internet_sender: None,
        source: None,
    };
    for key in &keys {
        client.unrecorded.lock().unwrap().insert(key.clone(), ("sent", None, None));
    }

    let log = Arc::new(Mutex::new(Vec::<u8>::new()));
    let w = log.clone();
    let subscriber =
        tracing_subscriber::fmt().json().with_writer(move || LogWriter(w.clone())).finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for _ in 0..2 {
        assert_eq!(client.poll().await.unwrap(), 0);
    }
    assert!(client.unrecorded.lock().unwrap().is_empty());

    let output = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    let events: Vec<serde_json::Value> =
        output.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    for (key, state, event) in [
        (&keys[0], "rejected", "changed while in flight"),
        (&keys[1], "sent", "outcome recorded at last"),
    ] {
        let k = key.clone();
        let now = store.read(move |s| s.delivery_state(&k)).await.unwrap().unwrap().unwrap();
        assert_eq!(now, state);
        let lines: Vec<_> =
            events.iter().filter(|e| e["fields"]["message_id"] == key.message_id).collect();
        assert_eq!(lines.len(), 1, "{output}");
        assert!(lines[0]["fields"]["message"].as_str().unwrap().contains(event), "{output}");
    }
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
