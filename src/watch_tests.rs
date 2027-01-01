use crate::Host;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

const APPLE_EPOCH: f64 = 978307200.0;
const ACK_INTERVAL_MS: i64 = 1800000;

static NEXT_FIXTURE: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    dir: PathBuf,
    messages: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let serial = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("wa-watches-{}-{serial}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let messages = dir.join("ChatStorage.sqlite");
        Connection::open(&messages).unwrap().execute_batch("
                CREATE TABLE ZWACHATSESSION (Z_PK INTEGER PRIMARY KEY, ZCONTACTJID TEXT, ZPARTNERNAME TEXT);
                CREATE TABLE ZWAMESSAGE (Z_PK INTEGER PRIMARY KEY, ZCHATSESSION INTEGER, ZMESSAGEDATE REAL, ZTEXT TEXT, ZISFROMME INTEGER);
                INSERT INTO ZWACHATSESSION VALUES (1, '123@lid', 'Carlos'), (2, '456@g.us', 'Cash Flow');
            ").unwrap();
        let state = dir.join("watches.sqlite");
        Self {
            dir,
            messages,
            state,
        }
    }

    fn invoke(&self, mode: &str, args: Value) -> Value {
        Host::fixture(&self.messages, &self.state)
            .run(mode, &serde_json::to_vec(&args).unwrap())
            .unwrap()
            .unwrap_or_default()
    }

    fn args(&self) -> Value {
        json!({
            "t3Thread":{"environmentId":"test-environment","threadId":"test-thread"},
            "kind":"dm","target":{"userId":"123@lid"},
            "sinceTs":"1790000000","requireAck":true,"includeMessageText":true,
            "webhookUrl":"https://relay.t3.codes/fixture-webhook"
        })
    }

    fn add(&self, id: i64, chat: i64, time: i64, text: &str, own: bool) {
        Connection::open(&self.messages)
            .unwrap()
            .execute(
                "INSERT INTO ZWAMESSAGE VALUES (?1,?2,?3,?4,?5)",
                params![id, chat, time as f64 / 1000.0 - APPLE_EPOCH, text, own],
            )
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

#[test]
fn scans_only_the_exact_chat_replays_late_rows_and_inlines_the_sender_and_text() {
    let fixture = Fixture::new();
    let now = 1_790_000_000_000;
    let mut args = fixture.args();
    let watch = fixture.invoke("create", json!({"args":args,"now":now}));
    assert!(watch.to_string().find("fixture-webhook").is_none());
    args.as_object_mut().unwrap().remove("webhookUrl");
    assert_eq!(
        watch["id"],
        fixture.invoke("create", json!({"args":args,"now":now}))["id"]
    );

    fixture.add(1, 1, now - 1_000, "historical", false);
    fixture.add(2, 2, now + 3_000, "other group", false);
    fixture.add(
        3,
        1,
        now + 2_000,
        "The rooftop is booked for Friday at 6.",
        false,
    );
    fixture.add(4, 1, now + 3_000, "Soy el agente de IA de Alex.", true);
    fixture.add(5, 1, now + 2_000, "manual reply at same timestamp", true);

    let inline = fixture.invoke("scan", json!({"now":now + 4_000,"error":null}));
    let first = fixture.invoke("claim", json!({"now":now + 4_000}));
    assert_eq!(first["message_id"], 3);
    let body = fixture.invoke("body", json!({"delivery":first,"cache":inline}));
    assert_eq!(body["key"], "123@lid:3");
    assert_eq!(body["latestTs"], "1790000002.000");
    assert_eq!(
        body["messagesText"],
        "Carlos: The rooftop is booked for Friday at 6."
    );
    fixture.invoke("finish", json!({"delivery":first,"now":now + 4_000}));
    let same_time = fixture.invoke("claim", json!({"now":now + 4_000}));
    assert_eq!(same_time["message_id"], 5);
    fixture.invoke("finish", json!({"delivery":same_time,"now":now + 4_000}));
    assert!(
        fixture
            .invoke("claim", json!({"now":now + 4_000}))
            .is_null()
    );

    // A restart sees a late sync within the replay window without re-enqueuing known IDs.
    fixture.add(6, 1, now + 1_000, "late sync", false);
    let last_ok = fixture.invoke("list", json!({"now":now}))[0]["lastOkAt"].clone();
    let unavailable = "WhatsApp Desktop is closed; incoming messages are not syncing";
    fixture.invoke("scan", json!({"now":now + 5_000,"error":unavailable}));
    let degraded = &fixture.invoke("list", json!({"now":now}))[0];
    assert_eq!(degraded["lastError"], unavailable);
    assert_eq!(degraded["lastOkAt"], last_ok);
    let late = fixture.invoke("claim", json!({"now":now + 5_000}));
    assert_eq!(late["message_id"], 6);
    assert!(
        fixture
            .invoke("claim", json!({"now":now + 5_000}))
            .is_null()
    );
    fixture.invoke("scan", json!({"now":now + 6_000,"error":null}));
    let rows = fixture.invoke(
        "list",
        json!({"now":now,"thread":{"environmentId":"test-environment","threadId":"test-thread"}}),
    );
    assert_eq!(rows[0]["wakes"], 2);
    assert_ne!(rows[0]["lastOkAt"], last_ok);
    assert_eq!(rows[0]["lastError"], Value::Null);
    let other = fixture.invoke(
        "list",
        json!({"now":now,"thread":{"environmentId":"wrong-environment","threadId":"test-thread"}}),
    );
    assert!(other.as_array().unwrap().is_empty());
}

#[test]
fn delivery_keeps_the_same_key_on_http_failure_and_ack_stops_a_claimed_retry() {
    let fixture = Fixture::new();
    let now = 1_790_000_000_000;
    let watch = fixture.invoke("create", json!({"args":fixture.args(),"now":now}));
    let id = watch["id"].as_str().unwrap();
    fixture.add(1, 1, now + 1_000, "first", false);

    fixture.invoke("scan", json!({"now":now + 2_000,"error":null}));
    let first = fixture.invoke("claim", json!({"now":now + 2_000}));
    assert!(
        fixture
            .invoke("claim", json!({"now":now + 2_000}))
            .is_null()
    );
    fixture.invoke(
        "finish",
        json!({"delivery":first,"now":now + 2_000,"error":"T3 webhook returned HTTP 503"}),
    );
    let retry = fixture.invoke("claim", json!({"now":now + 12_000}));
    let body = |d: &Value| fixture.invoke("body", json!({"delivery":d,"cache":[]}));
    assert_eq!(body(&first)["deliveryKey"], body(&retry)["deliveryKey"]);
    fixture.invoke("finish", json!({"delivery":retry,"now":now + 12_000}));
    let resend_at = now + 12_000 + ACK_INTERVAL_MS;
    let resend = fixture.invoke("claim", json!({"now":resend_at}));
    assert_ne!(body(&retry)["deliveryKey"], body(&resend)["deliveryKey"]);
    let result = fixture.invoke("ack", json!({"id":id,"keys":["123@lid:1","wrong@lid:1"]}));
    assert_eq!(
        result,
        json!({"acked":["123@lid:1"],"unknown":["wrong@lid:1"]})
    );
    fixture.invoke("finish", json!({"delivery":resend,"now":resend_at}));
    assert!(
        fixture
            .invoke("claim", json!({"now":resend_at + ACK_INTERVAL_MS}))
            .is_null()
    );
    assert_eq!(
        fixture.invoke("list", json!({"now":now}))[0]["errorCount"],
        0
    );
}
