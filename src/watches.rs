use crate::reader::Reader;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env, fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const APPLE_EPOCH: f64 = 978_307_200.0;
const POLL_INTERVAL: Duration = Duration::from_secs(10);
const REPLAY_MS: i64 = 5 * 60 * 1000;
const ACK_INTERVAL_MS: i64 = 30 * 60 * 1000;
const DELIVERY_LEASE_MS: i64 = 30 * 1000;
const DEFAULT_WATCH_MS: i64 = 72 * 60 * 60 * 1000;
const MAX_WATCH_MS: i64 = 168 * 60 * 60 * 1000;
const MAX_RESENDS: i64 = 48;
const MAX_POSTS_PER_CYCLE: usize = 20;
const DESKTOP_CLOSED_ERROR: &str = "WhatsApp Desktop is closed; incoming messages are not syncing";

const SCHEMA: &str = "
    PRAGMA foreign_keys=ON;
    PRAGMA secure_delete=ON;
    PRAGMA journal_mode=WAL;
    CREATE TABLE IF NOT EXISTS watch (
        id TEXT PRIMARY KEY NOT NULL DEFAULT ('ww_' || lower(hex(randomblob(16)))),
        kind TEXT NOT NULL,
        channel TEXT NOT NULL,
        environment TEXT NOT NULL,
        thread TEXT NOT NULL,
        label TEXT,
        require_ack INTEGER NOT NULL,
        hook TEXT,
        since_ms INTEGER NOT NULL,
        high_ms INTEGER NOT NULL,
        expires_ms INTEGER NOT NULL,
        include_message_text INTEGER NOT NULL DEFAULT 0,
        last_ok_ms INTEGER,
        last_event_ms INTEGER,
        last_delivered_ms INTEGER,
        scan_error TEXT,
        wakes INTEGER NOT NULL DEFAULT 0,
        UNIQUE (kind, channel, environment, thread)
    );
    CREATE TABLE IF NOT EXISTS delivery (
        watch TEXT NOT NULL REFERENCES watch(id) ON DELETE CASCADE,
        message_id INTEGER NOT NULL,
        time_ms INTEGER NOT NULL,
        due_ms INTEGER,
        require_ack INTEGER NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0,
        try_token INTEGER NOT NULL DEFAULT 0,
        include_message_text INTEGER NOT NULL DEFAULT 0,
        acked INTEGER NOT NULL DEFAULT 0,
        failures INTEGER NOT NULL DEFAULT 0,
        error TEXT,
        PRIMARY KEY (watch, message_id)
    );
    CREATE INDEX IF NOT EXISTS delivery_due ON delivery(due_ms) WHERE due_ms IS NOT NULL;
    CREATE TABLE IF NOT EXISTS watch_target (
        watch TEXT NOT NULL REFERENCES watch(id) ON DELETE CASCADE,
        channel TEXT NOT NULL,
        since_ms INTEGER NOT NULL,
        high_ms INTEGER NOT NULL,
        scan_error TEXT,
        PRIMARY KEY (watch, channel)
    );
    CREATE TABLE IF NOT EXISTS watch_create_key (
        key TEXT PRIMARY KEY NOT NULL,
        watch TEXT NOT NULL REFERENCES watch(id) ON DELETE CASCADE,
        require_ack INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS desktop_recovery (
        id INTEGER PRIMARY KEY CHECK (id=1),
        first_ms INTEGER NOT NULL,
        due_ms INTEGER NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0
    );
";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the Unix epoch")
        .as_millis() as i64
}

fn db_path() -> Result<PathBuf> {
    let path = match env::var_os("WHATSAPP_WATCH_DB") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME").ok_or("HOME must be set")?)
            .join("Library/Application Support/whatsapp-mcp/watches.sqlite"),
    };
    if !path.is_absolute() {
        return Err("WHATSAPP_WATCH_DB must be an absolute path".into());
    }
    Ok(path)
}

fn open(path: &Path) -> Result<Connection> {
    let parent = path.parent().ok_or("Watch database directory is missing")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)?;
    if file.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err("Watch database permissions must be private (0600)".into());
    }
    let mut db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(SCHEMA)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Only pre-upgrade watches and queued events had implicit inline delivery.
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('watch') WHERE name='include_message_text')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        tx.execute(
            "ALTER TABLE watch ADD COLUMN include_message_text INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
        tx.execute(
            "UPDATE watch SET include_message_text=1, expires_ms=COALESCE(expires_ms,?1)",
            [now_ms() + DEFAULT_WATCH_MS],
        )?;
    }
    let columns = {
        let mut stmt = tx.prepare("PRAGMA table_info(delivery)")?;
        stmt.query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !columns
        .iter()
        .any(|column| column == "include_message_text")
    {
        tx.execute(
            "ALTER TABLE delivery ADD COLUMN include_message_text INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
        tx.execute("UPDATE delivery SET include_message_text=1", [])?;
    }
    for (name, sql) in [
        ("channel", "ALTER TABLE delivery ADD COLUMN channel TEXT"),
        (
            "acked_ms",
            "ALTER TABLE delivery ADD COLUMN acked_ms INTEGER",
        ),
        (
            "last_posted_ms",
            "ALTER TABLE delivery ADD COLUMN last_posted_ms INTEGER",
        ),
        (
            "exhausted_ms",
            "ALTER TABLE delivery ADD COLUMN exhausted_ms INTEGER",
        ),
    ] {
        if !columns.iter().any(|column| column == name) {
            tx.execute(sql, [])?;
        }
    }
    tx.execute(
        "INSERT OR IGNORE INTO watch_target (watch,channel,since_ms,high_ms,scan_error)
         SELECT id,channel,since_ms,high_ms,scan_error FROM watch",
        [],
    )?;
    tx.commit()?;
    Ok(db)
}

pub fn definitions() -> [(&'static str, &'static str, Value, Vec<&'static str>); 6] {
    let string = json!({"type":"string","minLength":1});
    let thread = json!({"type":"object","properties":{"environmentId":string,"threadId":string},"required":["environmentId","threadId"],"additionalProperties":false});
    [
        (
            "watches.create",
            "Wake a T3 thread for new WhatsApp messages. Use a chat JID from find_chats. New watches need a T3 webhook. Set requireAck:true for retries until a completion worker or the receiving agent calls watches.ack. New watches send metadata only and expire in 72 hours by default. Only with permission, set includeMessageText:true and template {{body.messagesText}} for untrusted sender and text. T3 can log the webhook body. Use {{body.deliveryKey}} for webhook deduplication.",
            json!({
                "t3Thread":thread,"kind":{"type":"string","enum":["dm","conversation"]},
                "target":{"type":"object","properties":{"channel":string,"userId":string},"additionalProperties":false},
                "sinceTs":{"type":["string","null"],"description":"Unix epoch seconds as a decimal string. Defaults to now."},
                "requireAck":{"type":"boolean"},"expiresAt":{"type":["string","null"],"description":"ISO timestamp with timezone, at most 168 hours from now. Omit to keep an existing expiry."},
                "includeMessageText":{"type":"boolean","description":"Include sender and text in T3 webhook bodies for new events. Defaults to false for new watches. Omit to keep the existing choice."},
                "idempotencyKey":{"type":"string","minLength":1,"maxLength":256},"label":{"type":"string","maxLength":120},"webhookUrl":{"type":"string","description":"Private T3 scheduled task webhook URL"}
            }),
            vec!["t3Thread", "kind", "target"],
        ),
        (
            "watches.list",
            "List WhatsApp watches with health and optionally filter by T3 thread.",
            json!({"t3Thread":thread}),
            vec![],
        ),
        (
            "watches.pending",
            "Open wakes for one WhatsApp watch, with delivery state and retry timing. No message content.",
            json!({"id":string,"limit":{"type":"integer","minimum":1,"maximum":100,"default":100}}),
            vec!["id"],
        ),
        (
            "watches.subscribe",
            "Add exact WhatsApp chat JIDs to a watch from now, without changing its webhook or existing cursors.",
            json!({"id":string,"channels":{"type":"array","minItems":1,"maxItems":50,"items":string}}),
            vec!["id", "channels"],
        ),
        (
            "watches.ack",
            "Acknowledge handled wake keys so a requireAck watch stops retrying them.",
            json!({"id":string,"keys":{"type":"array","minItems":1,"maxItems":100,"items":string}}),
            vec!["id", "keys"],
        ),
        (
            "watches.delete",
            "Remove a WhatsApp watch and its pending deliveries.",
            json!({"id":string}),
            vec!["id"],
        ),
    ]
}

fn t3_thread(value: &Value) -> Result<(&str, &str)> {
    let field = |name: &str| {
        value[name].as_str().filter(|v| {
            !v.is_empty()
                && v.len() < 256
                && v.bytes().all(|c| {
                    c.is_ascii_alphanumeric()
                        || b":_-".contains(&c)
                        || (name == "threadId" && c == b'%')
                })
        })
    };
    field("environmentId")
        .zip(field("threadId"))
        .ok_or_else(|| "t3Thread {environmentId, threadId} is required".into())
}

fn active_hook(value: &str) -> bool {
    value
        .strip_prefix("https://relay.t3.codes/")
        .is_some_and(|path| {
            !path.is_empty()
                && path.len() <= 4096
                && path
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"/._~?&=%+-".contains(&c))
        })
}

fn watch_channel(args: &Value) -> Result<(&str, &str)> {
    let kind = args["kind"].as_str().unwrap_or_default();
    let target = &args["target"];
    let (field, message) = match kind {
        "dm" => ("userId", "dm needs target {userId} with a direct chat JID"),
        "conversation" => (
            "channel",
            "conversation needs target {channel} with a chat JID",
        ),
        _ => return Err("kind must be dm or conversation".into()),
    };
    let channel = target[field]
        .as_str()
        .filter(|jid| valid_channel(jid, kind == "conversation"))
        .ok_or(message)?;
    Ok((kind, channel))
}

fn valid_channel(jid: &str, allow_group: bool) -> bool {
    let Some((id, server)) = jid.split_once('@') else {
        return false;
    };
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|c| c.is_ascii_digit() || c == b'-')
        && match server {
            "lid" | "s.whatsapp.net" | "c.us" => true,
            "g.us" => allow_group,
            _ => false,
        }
}

fn require_visible_chat(reader: &Reader, channel: &str) -> Result<()> {
    let matches = reader.read("find_chats", &json!({"query":channel,"limit":100}))?;
    if !matches["chats"]
        .as_array()
        .is_some_and(|chats| chats.iter().any(|chat| chat["id"] == channel))
    {
        return Err("The exact chat JID is not visible in WhatsApp; use find_chats".into());
    }
    Ok(())
}

fn expiry(db: &Connection, value: &Value) -> Result<Option<i64>> {
    if value.is_null() {
        return Ok(None);
    }
    let date = value
        .as_str()
        .filter(|date| {
            date.contains('T')
                && (date.ends_with('Z') || date.get(19..).is_some_and(|tz| tz.contains(['+', '-'])))
        })
        .ok_or("expiresAt must be an ISO timestamp with a timezone")?;
    let ms = db.query_row(
        "SELECT CAST(unixepoch(?, 'subsec') * 1000 AS INTEGER)",
        [date],
        |r| r.get::<_, Option<i64>>(0),
    )?;
    ms.map(Some)
        .ok_or_else(|| "expiresAt must be an ISO timestamp with a timezone".into())
}

fn since(value: &Value, now: i64) -> Result<i64> {
    if value.is_null() {
        // Incoming rows can have second-resolution timestamps even when the
        // local clock has milliseconds. Include the current second.
        return Ok(now - now.rem_euclid(1000) - 1);
    }
    value
        .as_str()
        .filter(|s| {
            !s.is_empty() && s.len() <= 20 && s.bytes().all(|c| c.is_ascii_digit() || c == b'.')
        })
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|seconds| *seconds < 253_402_300_800.0)
        .map(|seconds| (seconds * 1000.0).round() as i64)
        .ok_or_else(|| "sinceTs must be a Unix timestamp in decimal seconds".into())
}

fn create(db: &mut Connection, reader: &Reader, args: &Value, now: i64) -> Result<Value> {
    let (environment, thread) = t3_thread(&args["t3Thread"])?;
    let (kind, channel) = watch_channel(args)?;
    let key = args
        .get("idempotencyKey")
        .map(|v| {
            v.as_str()
                .filter(|s| !s.trim().is_empty() && s.len() <= 256)
                .ok_or("idempotencyKey must be a nonempty string of at most 256 bytes")
        })
        .transpose()?;
    let include_text = args
        .get("includeMessageText")
        .map(|v| v.as_bool().ok_or("includeMessageText must be a boolean"))
        .transpose()?;
    let require_ack = args
        .get("requireAck")
        .map(|v| v.as_bool().ok_or("requireAck must be a boolean"))
        .transpose()?;

    let identity = (
        kind,
        channel,
        environment,
        thread,
        require_ack.unwrap_or(false),
    );
    let hook = args
        .get("webhookUrl")
        .map(|v| {
            v.as_str()
                .filter(|v| active_hook(v))
                .ok_or("webhookUrl must be a T3 webhook URL on https://relay.t3.codes")
        })
        .transpose()?;
    if let Some(id) = lookup_create_key(db, key, identity, include_text, hook)? {
        let mut row = watch_row(db, &id, now)?;
        row["created"] = json!(false);
        return Ok(row);
    }

    let expires = expiry(db, &args["expiresAt"])?;
    let since = since(&args["sinceTs"], now)?;
    let label = args
        .get("label")
        .map(|v| {
            v.as_str()
                .filter(|s| s.chars().count() <= 120)
                .ok_or("label must be at most 120 characters")
        })
        .transpose()?;
    if expires.is_some_and(|expires| expires <= now || expires > now + MAX_WATCH_MS) {
        return Err("expiresAt must be in the future and at most 168 hours away".into());
    }
    require_visible_chat(reader, channel)?;

    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(id) = lookup_create_key(&tx, key, identity, include_text, hook)? {
        tx.commit()?;
        let mut row = watch_row(db, &id, now)?;
        row["created"] = json!(false);
        return Ok(row);
    }
    tx.execute("DELETE FROM watch WHERE kind=?1 AND channel=?2 AND environment=?3 AND thread=?4 AND (hook IS NULL OR expires_ms <= ?5)",
        params![kind, channel, environment, thread, now])?;
    let existing = tx.query_row(
        "SELECT id,require_ack,include_message_text,hook FROM watch WHERE kind=?1 AND channel=?2 AND environment=?3 AND thread=?4 AND hook IS NOT NULL",
        params![kind, channel, environment, thread], |row| Ok((row.get::<_, String>(0)?,row.get::<_,bool>(1)?,row.get::<_, bool>(2)?,row.get::<_, String>(3)?)),
    ).optional()?;
    let (id, created) = if let Some((id, saved_ack, saved_text, saved_hook)) = existing {
        if key.is_some() {
            if saved_ack != require_ack.unwrap_or(false)
                || include_text.is_some_and(|v| v != saved_text)
                || hook.is_some_and(|v| v != saved_hook)
            {
                return Err(
                    "The existing watch has different settings. To update it, omit idempotencyKey."
                        .into(),
                );
            }
        } else {
            tx.execute("UPDATE watch SET label=COALESCE(?2,label), require_ack=COALESCE(?3,require_ack),
                hook=COALESCE(?4,hook), expires_ms=COALESCE(?5,expires_ms), include_message_text=COALESCE(?6,include_message_text)
                WHERE id=?1", params![id, label, require_ack, hook, expires, include_text])?;
            if include_text == Some(false) {
                tx.execute("UPDATE delivery SET include_message_text=0 WHERE watch=?1 AND due_ms IS NOT NULL", [&id])?;
            }
            if require_ack == Some(false) {
                tx.execute(
                    "UPDATE delivery SET due_ms=NULL,error=NULL,exhausted_ms=NULL WHERE watch=?1 AND attempts>0",
                    [&id],
                )?;
            }
        }
        (id, false)
    } else {
        let hook = hook.ok_or("A T3 webhook URL is required for a new WhatsApp watch")?;
        let id: String = tx.query_row(
            "INSERT INTO watch (kind, channel, environment, thread, label, require_ack, hook, since_ms, high_ms, expires_ms, include_message_text)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8,?9,?10) RETURNING id",
            params![kind, channel, environment, thread, label, require_ack.unwrap_or(false), hook, since, expires.unwrap_or(now + DEFAULT_WATCH_MS), include_text.unwrap_or(false)],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO watch_target (watch,channel,since_ms,high_ms) VALUES (?1,?2,?3,?3)",
            params![id, channel, since],
        )?;
        (id, true)
    };
    if let Some(key) = key {
        tx.execute(
            "INSERT INTO watch_create_key (key,watch,require_ack) VALUES (?1,?2,?3)",
            params![key, id, require_ack.unwrap_or(false)],
        )?;
    }
    tx.commit()?;
    let mut row = watch_row(db, &id, now)?;
    row["created"] = json!(created);
    Ok(row)
}

fn lookup_create_key(
    db: &Connection,
    key: Option<&str>,
    identity: (&str, &str, &str, &str, bool),
    include_text: Option<bool>,
    hook: Option<&str>,
) -> Result<Option<String>> {
    let Some(key) = key else { return Ok(None) };
    let existing = db
        .query_row(
            "SELECT w.id,w.kind,w.channel,w.environment,w.thread,k.require_ack,w.include_message_text,w.hook
         FROM watch_create_key k JOIN watch w ON w.id=k.watch WHERE k.key=?1",
            [key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, bool>(5)?,
                    row.get::<_, bool>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()?;
    let Some((id, kind, channel, environment, thread, require_ack, saved_text, saved_hook)) =
        existing
    else {
        return Ok(None);
    };
    if (
        kind.as_str(),
        channel.as_str(),
        environment.as_str(),
        thread.as_str(),
        require_ack,
    ) != identity
        || include_text.is_some_and(|v| v != saved_text)
        || hook.is_some_and(|v| Some(v) != saved_hook.as_deref())
    {
        return Err("idempotencyKey is already used for a different watch request".into());
    }
    Ok(Some(id))
}

fn watch_row(db: &Connection, id: &str, now: i64) -> Result<Value> {
    list(db, None, now)?
        .into_iter()
        .find(|row| row["id"] == id)
        .ok_or_else(|| "no such watch".into())
}

fn list(db: &Connection, thread: Option<(&str, &str)>, now: i64) -> Result<Vec<Value>> {
    let (environment, thread) = thread.unzip();
    let mut stmt = db.prepare("
        SELECT id, kind, channel, environment, thread, label, require_ack, hook IS NOT NULL, wakes,
            strftime('%Y-%m-%dT%H:%M:%fZ', last_event_ms / 1000.0, 'unixepoch'),
            strftime('%Y-%m-%dT%H:%M:%fZ', last_delivered_ms / 1000.0, 'unixepoch'),
            strftime('%Y-%m-%dT%H:%M:%fZ', last_ok_ms / 1000.0, 'unixepoch'),
            COALESCE(scan_error, (SELECT error FROM delivery WHERE watch=w.id AND error IS NOT NULL ORDER BY time_ms DESC LIMIT 1)),
            (scan_error IS NOT NULL) + (SELECT count(*) FROM delivery WHERE watch=w.id AND error IS NOT NULL),
            strftime('%Y-%m-%dT%H:%M:%fZ', expires_ms / 1000.0, 'unixepoch'),
            hook IS NOT NULL AND expires_ms > ?1,
            (SELECT json_group_array(channel) FROM
                (SELECT channel FROM watch_target WHERE watch=w.id ORDER BY channel)),
            (SELECT count(*) FROM delivery WHERE watch=w.id AND acked=0 AND due_ms IS NOT NULL AND attempts=0),
            (SELECT count(*) FROM delivery WHERE watch=w.id AND acked=0 AND due_ms IS NOT NULL AND attempts>0),
            (SELECT count(*) FROM delivery WHERE watch=w.id AND acked=0 AND due_ms IS NULL AND (exhausted_ms IS NOT NULL OR error='Wake was not acknowledged after 48 re-sends')),
            (SELECT strftime('%Y-%m-%dT%H:%M:%fZ',max(acked_ms)/1000.0,'unixepoch') FROM delivery WHERE watch=w.id),include_message_text
        FROM watch w WHERE ?2 IS NULL OR (environment=?2 AND thread=?3) ORDER BY rowid")?;
    let rows = stmt.query_map(params![now, environment, thread], |r| {
        let channel: String = r.get(2)?;
        let kind: String = r.get(1)?;
        let mut target = json!({"channel":channel});
        if kind == "dm" {
            target["userId"] = json!(channel);
        }
        let channels: String = r.get(16)?;
        let channels: Vec<String> = serde_json::from_str(&channels).map_err(|error|
            rusqlite::Error::FromSqlConversionFailure(16, rusqlite::types::Type::Text, Box::new(error)))?;
        Ok(json!({
            "id":r.get::<_, String>(0)?,"kind":kind,"target":target,"channels":channels,
            "t3Thread":{"environmentId":r.get::<_, String>(3)?,"threadId":r.get::<_, String>(4)?},
            "label":r.get::<_, Option<String>>(5)?,"requireAck":r.get::<_, bool>(6)?,"hasWebhook":r.get::<_, bool>(7)?,
            "wakes":r.get::<_, i64>(8)?,"lastEventAt":r.get::<_, Option<String>>(9)?,
            "lastDeliveredAt":r.get::<_, Option<String>>(10)?,"lastOkAt":r.get::<_, Option<String>>(11)?,
            "lastError":r.get::<_, Option<String>>(12)?,"errorCount":r.get::<_, i64>(13)?,
            "expiresAt":r.get::<_, Option<String>>(14)?,"enabled":r.get::<_, bool>(15)?,"includeMessageText":r.get::<_,bool>(21)?,
            "deliveries":{"pending":r.get::<_,i64>(17)?,"awaitingAck":r.get::<_,i64>(18)?,
                "exhausted":r.get::<_,i64>(19)?,"lastAckAt":r.get::<_,Option<String>>(20)?}
        }))
    })?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn subscribe(
    db: &mut Connection,
    reader: &Reader,
    id: &str,
    channels: &Value,
    now: i64,
) -> Result<Value> {
    let channels = channels
        .as_array()
        .filter(|channels| (1..=50).contains(&channels.len()))
        .ok_or("channels must contain 1–50 exact chat JIDs")?;
    let channels = channels
        .iter()
        .map(|v| {
            v.as_str()
                .filter(|jid| valid_channel(jid, true))
                .ok_or("Invalid chat JID")
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut new_channels = Vec::new();
    for channel in channels {
        let exists = db
            .query_row(
                "SELECT 1 FROM watch_target WHERE watch=?1 AND channel=?2",
                params![id, channel],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists && !new_channels.contains(&channel) {
            require_visible_chat(reader, channel)?;
            new_channels.push(channel);
        }
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active = tx
        .query_row(
            "SELECT hook IS NOT NULL AND expires_ms > ?2 FROM watch WHERE id=?1",
            params![id, now],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .ok_or("no such watch")?;
    if !active {
        return Err("Cannot subscribe to an inactive watch".into());
    }
    let since = since(&Value::Null, now)?;
    let mut added = Vec::new();
    for channel in new_channels {
        if tx.execute(
            "INSERT OR IGNORE INTO watch_target (watch,channel,since_ms,high_ms) VALUES (?1,?2,?3,?3)",
            params![id,channel,since],
        )? > 0 {
            added.push(channel);
        }
    }
    tx.commit()?;
    let mut row = watch_row(db, id, now)?;
    row["added"] = json!(added);
    Ok(row)
}

fn pending(db: &Connection, id: &str, limit: &Value) -> Result<Value> {
    let limit = if limit.is_null() {
        100
    } else {
        limit
            .as_i64()
            .filter(|n| (1..=100).contains(n))
            .ok_or("limit must be 1–100")?
    };
    if db
        .query_row("SELECT 1 FROM watch WHERE id=?1", [id], |_| Ok(()))
        .optional()?
        .is_none()
    {
        return Err("no such watch".into());
    }
    let mut stmt = db.prepare("
        SELECT COALESCE(d.channel,w.channel),message_id,attempts,
            CASE WHEN due_ms IS NULL THEN 'exhausted' WHEN attempts>0 THEN 'awaiting_ack' ELSE 'pending' END,
            strftime('%Y-%m-%dT%H:%M:%fZ',due_ms/1000.0,'unixepoch'),
            strftime('%Y-%m-%dT%H:%M:%fZ',last_posted_ms/1000.0,'unixepoch'),
            strftime('%Y-%m-%dT%H:%M:%fZ',exhausted_ms/1000.0,'unixepoch')
        FROM delivery d JOIN watch w ON w.id=d.watch
        WHERE d.watch=?1 AND acked=0 AND (due_ms IS NOT NULL OR exhausted_ms IS NOT NULL
            OR error='Wake was not acknowledged after 48 re-sends')
        ORDER BY time_ms,message_id LIMIT ?2")?;
    let rows = stmt.query_map(params![id,limit], |r| {
        let channel: String = r.get(0)?;
        let message_id: i64 = r.get(1)?;
        Ok(json!({"eventKey":format!("{channel}:{message_id}"),"channel":channel,"messageId":message_id,
            "attempts":r.get::<_,i64>(2)?,"state":r.get::<_,String>(3)?,
            "nextAttemptAt":r.get::<_,Option<String>>(4)?,"lastPostedAt":r.get::<_,Option<String>>(5)?,
            "exhaustedAt":r.get::<_,Option<String>>(6)?}))
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"id":id,"pending":rows}))
}

fn ack(db: &mut Connection, id: &str, keys: &Value) -> Result<Value> {
    let keys = keys
        .as_array()
        .filter(|keys| (1..=100).contains(&keys.len()))
        .ok_or("keys must contain 1–100 wake keys")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_ms();
    let mut acked = Vec::new();
    let mut unknown = Vec::new();
    for key in keys {
        let key = key
            .as_str()
            .filter(|s| !s.is_empty() && s.len() < 100)
            .ok_or("Invalid wake key")?;
        let found = match key.rsplit_once(':') {
            Some((channel, part)) => tx.execute(
                "UPDATE delivery SET acked=1, due_ms=NULL, error=NULL, acked_ms=COALESCE(acked_ms,?4)
                 WHERE watch=?1 AND message_id=?2 AND try_token>0
                 AND COALESCE(channel,(SELECT channel FROM watch WHERE id=?1))=?3",
                params![id, part.parse::<i64>().ok(), channel, now])?,
            None => 0,
        };
        if found > 0 {
            acked.push(key);
        } else {
            unknown.push(key);
        }
    }
    tx.commit()?;
    Ok(json!({"acked":acked,"unknown":unknown}))
}

pub fn call(reader: &Reader, tool: &str, args: &Value) -> Result<Value> {
    let mut db = open(&db_path()?)?;
    let now = now_ms();
    match tool {
        "watches.create" => create(&mut db, reader, args, now),
        "watches.list" => {
            Ok(json!({"watches":list(&db, args.get("t3Thread").map(t3_thread).transpose()?, now)?}))
        }
        "watches.ack" | "watches.delete" | "watches.subscribe" | "watches.pending" => {
            let id = args["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or("id is required")?;
            match tool {
                "watches.ack" => return ack(&mut db, id, &args["keys"]),
                "watches.subscribe" => {
                    return subscribe(&mut db, reader, id, &args["channels"], now);
                }
                "watches.pending" => return pending(&db, id, &args["limit"]),
                _ => {}
            }
            if db.execute("DELETE FROM watch WHERE id=?1", [id])? == 0 {
                return Err("no such watch".into());
            }
            Ok(json!({"deleted":true,"id":id}))
        }
        _ => Err("Unknown watch tool".into()),
    }
}

struct Watch {
    id: String,
    channel: String,
    since_ms: i64,
    high_ms: i64,
    include_text: bool,
}

// Reuse the local scan for fresh wakes without persisting message bodies in the watch database.
type InlineMessages = HashMap<(String, i64, i64), String>;

fn scan_watches(
    db: &mut Connection,
    reader: &Reader,
    now: i64,
    source_error: Option<&str>,
) -> Result<InlineMessages> {
    let mut inline = InlineMessages::new();
    db.execute(
        "UPDATE watch SET hook=NULL WHERE expires_ms <= ?1 AND hook IS NOT NULL",
        [now],
    )?;
    db.execute(
        "DELETE FROM delivery WHERE watch IN (SELECT id FROM watch WHERE expires_ms <= ?1)",
        [now],
    )?;
    let watches = {
        let mut stmt = db.prepare("SELECT w.id,t.channel,t.since_ms,t.high_ms,w.include_message_text FROM watch w
            JOIN watch_target t ON t.watch=w.id WHERE w.hook IS NOT NULL ORDER BY w.rowid,t.channel")?;
        stmt.query_map([], |r| {
            Ok(Watch {
                id: r.get(0)?,
                channel: r.get(1)?,
                since_ms: r.get(2)?,
                high_ms: r.get(3)?,
                include_text: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut completed = std::collections::BTreeSet::new();
    for watch in watches {
        match scan_chat(reader, &watch, &mut inline) {
            Ok((messages, high_ms)) => {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let mut inserted = 0;
                for (message_id, time_ms) in messages {
                    inserted += tx.execute(
                        "INSERT OR IGNORE INTO delivery (watch,message_id,time_ms,due_ms,require_ack,channel,include_message_text)
                         SELECT id,?2,?3,?4,require_ack,?5,include_message_text FROM watch WHERE id=?1 AND hook IS NOT NULL",
                        params![watch.id, message_id, time_ms, now, watch.channel],
                    )?;
                }
                tx.execute(
                    "UPDATE watch_target SET high_ms=MAX(high_ms,?3),scan_error=?4
                    WHERE watch=?1 AND channel=?2",
                    params![watch.id, watch.channel, high_ms, source_error],
                )?;
                tx.execute(
                    "UPDATE watch SET high_ms=CASE WHEN channel=?5 THEN MAX(high_ms,?2) ELSE high_ms END,
                     last_event_ms=CASE WHEN ?4 THEN ?3 ELSE last_event_ms END WHERE id=?1",
                    params![watch.id, high_ms, now, inserted > 0, watch.channel],
                )?;
                tx.commit()?;
            }
            Err(_) => {
                db.execute(
                    "UPDATE watch_target SET scan_error=COALESCE(?3,'Could not read the watched WhatsApp chat')
                    WHERE watch=?1 AND channel=?2",
                    params![watch.id, watch.channel, source_error],
                )?;
            }
        }
        completed.insert(watch.id);
    }
    for id in completed {
        db.execute("UPDATE watch SET
            scan_error=(SELECT scan_error FROM watch_target WHERE watch=?1 AND scan_error IS NOT NULL ORDER BY channel LIMIT 1),
            last_ok_ms=CASE WHEN NOT EXISTS(SELECT 1 FROM watch_target WHERE watch=?1 AND scan_error IS NOT NULL)
                THEN ?2 ELSE last_ok_ms END WHERE id=?1", params![id,now])?;
    }
    Ok(inline)
}

fn signed_agent_message(message: &Value) -> bool {
    if message["from_me"] != true {
        return false;
    }
    let text = message["text"].as_str().unwrap_or_default().to_lowercase();
    let last_line = text.trim_end().lines().last().unwrap_or_default();
    (last_line.starts_with("— ")
        && (last_line.ends_with(", ai agent")
            || last_line.ends_with("'s agent")
            || last_line.ends_with("’s agent")))
        || text.starts_with("soy el agente de ia de ")
}

fn message_time_ms(row: &Value) -> Option<i64> {
    row["timestamp"]
        .as_f64()
        .map(|seconds| ((seconds + APPLE_EPOCH) * 1000.0).round() as i64)
}

fn inline_text(row: &Value, channel: &str) -> String {
    let direct = !channel.ends_with("@g.us");
    let sender = if row["from_me"] == true {
        "You"
    } else {
        let name = row["chat_name"]
            .as_str()
            .filter(|s| direct && !s.is_empty());
        let from = row["from"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.ends_with("@g.us"));
        name.or(from)
            .unwrap_or(if direct { channel } else { "Unknown sender" })
    };
    let text = row["text"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("[No text]");
    let suffix = if row["text_truncated"] == 1 || row["text_truncated"] == true {
        " [truncated]"
    } else {
        ""
    };
    format!("{sender}: {text}{suffix}")
}

fn scan_chat(
    reader: &Reader,
    watch: &Watch,
    inline: &mut InlineMessages,
) -> Result<(Vec<(i64, i64)>, i64)> {
    let after_ms = watch.since_ms.max(watch.high_ms.saturating_sub(REPLAY_MS));
    let mut cursor = None;
    let mut messages = Vec::new();
    let mut high_ms = watch.high_ms;
    loop {
        let mut args = json!({"chat_id":watch.channel,"limit":100});
        if let Some(cursor) = &cursor {
            args["cursor"] = json!(cursor);
        }
        let page = reader.read("read_messages", &args)?;
        let rows = page["messages"]
            .as_array()
            .ok_or("Invalid messages page from the reader")?;
        for row in rows {
            let Some(time_ms) = message_time_ms(row) else {
                continue;
            };
            if time_ms <= after_ms {
                return Ok((messages, high_ms));
            }
            high_ms = high_ms.max(time_ms);
            if !signed_agent_message(row) {
                let id = row["id"]
                    .as_i64()
                    .ok_or("Invalid message id from the reader")?;
                messages.push((id, time_ms));
                if watch.include_text
                    && inline.len() < MAX_POSTS_PER_CYCLE
                    && row["chat_id"] == watch.channel
                {
                    inline
                        .entry((watch.channel.clone(), id, time_ms))
                        .or_insert_with(|| inline_text(row, &watch.channel));
                }
            }
        }
        let next = page["next_cursor"].as_str().map(str::to_owned);
        if next.is_none() {
            return Ok((messages, high_ms));
        }
        if next == cursor {
            return Err("The reader repeated an unchanged cursor".into());
        }
        cursor = next;
    }
}

struct Delivery {
    watch: String,
    message_id: i64,
    time_ms: i64,
    channel: String,
    hook: String,
    attempt: i64,
    token: i64,
    failures: i64,
    require_ack: bool,
    include_text: bool,
}

impl Delivery {
    fn message(&self, reader: &Reader, inline: &InlineMessages) -> Result<String> {
        if let Some(text) = inline.get(&(self.channel.clone(), self.message_id, self.time_ms)) {
            return Ok(text.clone());
        }
        // A retry may be older than the replay window. Seek just above the rounded
        // timestamp and verify the original chat and row even when timestamps tie.
        let before = self.time_ms.saturating_add(1) as f64 / 1000.0 - APPLE_EPOCH;
        let mut cursor = json!([before, i64::MAX]).to_string();
        loop {
            let page = reader.read(
                "read_messages",
                &json!({"chat_id":self.channel,"limit":100,"cursor":cursor}),
            )?;
            for row in page["messages"].as_array().ok_or("Invalid reader page")? {
                let Some(time_ms) = message_time_ms(row) else {
                    continue;
                };
                if time_ms < self.time_ms {
                    return Err("Message unavailable".into());
                }
                if time_ms == self.time_ms
                    && row["id"] == self.message_id
                    && row["chat_id"] == self.channel
                {
                    return Ok(inline_text(row, &self.channel));
                }
            }
            let next = page["next_cursor"]
                .as_str()
                .filter(|s| *s != cursor)
                .ok_or("Message unavailable")?;
            cursor = next.to_owned();
        }
    }

    fn body(&self, reader: &Reader, inline: &InlineMessages) -> Result<Value> {
        let key = format!("{}:{}", self.channel, self.message_id);
        let mut body = json!({
            "source":"whatsapp","provider":"whatsapp","watchId":self.watch,"channel":self.channel,
            "key":key,"eventKey":key,"requireAck":self.require_ack,
            "messageId":self.message_id,"latestTs":format!("{}.{:03}",self.time_ms / 1000,self.time_ms % 1000),
            "attempt":self.attempt,"deliveryKey":format!("{}:{key}:{}",self.watch,self.attempt)
        });
        if self.include_text {
            body["messagesText"] = json!(self.message(reader, inline)?);
        }
        Ok(body)
    }
}

fn claim(db: &mut Connection, now: i64) -> Result<Option<Delivery>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE delivery SET due_ms=NULL,error='Wake was not acknowledged after 48 re-sends',exhausted_ms=?1
         WHERE due_ms <= ?1 AND attempts > ?2 AND require_ack=1",
        params![now, MAX_RESENDS],
    )?;
    let delivery = tx.query_row(
        "SELECT d.watch, d.message_id, d.time_ms, COALESCE(d.channel,w.channel), w.hook, d.attempts, d.try_token+1, d.failures, d.require_ack AND w.require_ack, d.include_message_text AND w.include_message_text
         FROM delivery d JOIN watch w ON w.id=d.watch
         WHERE d.due_ms <= ?1 AND w.hook IS NOT NULL AND w.expires_ms > ?1
           AND (d.attempts=0 OR w.require_ack)
         ORDER BY d.time_ms, d.message_id LIMIT 1",
        [now],
        |r| Ok(Delivery {
            watch:r.get(0)?, message_id:r.get(1)?, time_ms:r.get(2)?, channel:r.get(3)?,
            hook:r.get(4)?, attempt:r.get(5)?, token:r.get(6)?,failures:r.get(7)?,require_ack:r.get(8)?,include_text:r.get(9)?,
        }),
    ).optional()?;
    if let Some(delivery) = &delivery {
        tx.execute(
            "UPDATE delivery SET due_ms=?3,try_token=?4 WHERE watch=?1 AND message_id=?2",
            params![
                delivery.watch,
                delivery.message_id,
                now + DELIVERY_LEASE_MS,
                delivery.token
            ],
        )?;
    }
    tx.commit()?;
    Ok(delivery)
}

fn post(
    db: &mut Connection,
    delivery: &Delivery,
    reader: &Reader,
    inline: &InlineMessages,
) -> std::result::Result<(), String> {
    let body = delivery
        .body(reader, inline)
        .map_err(|_| "Could not read the original WhatsApp message")?;
    post_to_t3(db, &delivery.watch, &delivery.hook, &body)
}

fn post_to_t3(
    db: &mut Connection,
    watch: &str,
    hook: &str,
    payload: &Value,
) -> std::result::Result<(), String> {
    // Looking up a retry can take longer than the watch has left. Confirm the
    // current destination and disclosure policy immediately before sending.
    let permitted = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM watch w WHERE w.id=?1 AND w.hook=?2 AND w.expires_ms>?3
         AND (?4 IS NULL OR EXISTS(SELECT 1 FROM delivery d
            WHERE d.watch=w.id AND d.message_id=?4 AND d.due_ms IS NOT NULL AND NOT d.acked
            AND (NOT ?5 OR (w.include_message_text AND d.include_message_text)))))",
            params![
                watch,
                hook,
                now_ms(),
                payload["messageId"].as_i64(),
                payload.get("messagesText").is_some()
            ],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| "Could not verify the current watch")?;
    if !permitted {
        return Err("Watch or delivery changed before posting".into());
    }
    if !active_hook(hook) {
        return Err("Invalid T3 webhook configuration".into());
    }
    // curl reads its URL and data from a pipe, so the webhook bearer URL does not appear
    // in process arguments. Disable the user's curl config and redirects.
    let mut curl = Command::new("/usr/bin/curl")
        .args([
            "--disable",
            "--config",
            "-",
            "--proto",
            "=https",
            "--silent",
            "--max-time",
            "10",
            "--output",
            "/dev/null",
            "--write-out",
            "%{http_code}",
            "--header",
            "Content-Type: application/json",
            "--request",
            "POST",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Could not start T3 webhook delivery")?;
    let body = payload
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let input = format!("url = \"{hook}\"\ndata-binary = \"{body}\"\n");
    let written = curl
        .stdin
        .take()
        .ok_or("Could not configure T3 webhook delivery")?
        .write_all(input.as_bytes());
    let output = curl
        .wait_with_output()
        .map_err(|_| "Could not finish T3 webhook delivery")?;
    if written.is_err() || !output.status.success() {
        return Err("Could not reach the T3 webhook".into());
    }
    let status = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or("No HTTP status from the T3 webhook")?;
    if matches!(status, 404 | 410) {
        retire_hook(db, watch, hook).map_err(|_| "Could not retire the missing T3 webhook")?;
    }
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(format!("T3 webhook returned HTTP {status}"))
    }
}

fn retire_hook(db: &mut Connection, watch: &str, hook: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // A replacement installed while curl was running must survive the old response.
    if tx.execute(
        "UPDATE watch SET hook=NULL, scan_error='T3 webhook gone. Create a new watch with a fresh webhook.'
         WHERE id=?1 AND hook=?2",
        params![watch, hook],
    )? > 0 {
        tx.execute("DELETE FROM delivery WHERE watch=?1", [watch])?;
    }
    tx.commit()?;
    Ok(())
}

fn finish(
    db: &mut Connection,
    delivery: &Delivery,
    now: i64,
    result: std::result::Result<(), String>,
) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (succeeded, next, error, failures) = match result {
        Ok(()) => (
            true,
            delivery.require_ack.then_some(now + ACK_INTERVAL_MS),
            None,
            0,
        ),
        Err(error) => {
            let failures = delivery.failures + 1;
            let delay_ms = (5_000_i64 << failures.min(8)).min(ACK_INTERVAL_MS);
            (false, Some(now + delay_ms), Some(error), failures)
        }
    };
    let changed = tx.execute(
        "UPDATE delivery SET attempts=attempts+?4, due_ms=CASE WHEN acked THEN NULL ELSE ?5 END,
         error=CASE WHEN acked THEN NULL ELSE ?6 END, failures=?7,
         last_posted_ms=CASE WHEN ?4 THEN ?8 ELSE last_posted_ms END
         WHERE watch=?1 AND message_id=?2 AND try_token=?3",
        params![
            delivery.watch,
            delivery.message_id,
            delivery.token,
            succeeded,
            next,
            error,
            failures,
            now
        ],
    )?;
    if changed > 0 && succeeded {
        tx.execute(
            "UPDATE watch SET last_delivered_ms=?2,wakes=wakes+1 WHERE id=?1",
            params![delivery.watch, now],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn cycle(db: &mut Connection, reader: &Reader) -> Result<()> {
    let source_error = desktop_source_error(reader);
    let now = now_ms();
    let inline = scan_watches(db, reader, now, source_error)?;
    if source_error == Some(DESKTOP_CLOSED_ERROR) {
        request_desktop_recovery(db, now)?;
    } else if source_error.is_none() {
        db.execute("DELETE FROM desktop_recovery", [])?;
    }
    for _ in 0..MAX_POSTS_PER_CYCLE {
        let Some(delivery) = claim(db, now_ms())? else {
            break;
        };
        let result = post(db, &delivery, reader, &inline);
        finish(db, &delivery, now_ms(), result)?;
    }
    Ok(())
}

fn request_desktop_recovery(db: &mut Connection, now: i64) -> Result<()> {
    let destination = db
        .query_row(
            "SELECT id, hook FROM watch WHERE hook IS NOT NULL AND expires_ms>?1 ORDER BY rowid LIMIT 1",
            [now],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((watch, hook)) = destination else {
        return Ok(());
    };
    db.execute(
        "INSERT OR IGNORE INTO desktop_recovery (id, first_ms, due_ms) VALUES (1,?1,?1)",
        [now],
    )?;
    let claimed = db
        .query_row(
            "UPDATE desktop_recovery SET due_ms=?2 WHERE id=1 AND due_ms<=?1 RETURNING first_ms,attempts",
            params![now, now + DELIVERY_LEASE_MS],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    let Some((first, attempt)) = claimed else {
        return Ok(());
    };
    let delivered = post_to_t3(
        db,
        &watch,
        &hook,
        &json!({
            "source": "whatsapp-health",
            "watchId": watch,
            "deliveryKey": format!("desktop-recovery:{first}:{attempt}"),
        }),
    )
    .is_ok();
    let delay = if delivered { ACK_INTERVAL_MS } else { 60_000 };
    db.execute(
        "UPDATE desktop_recovery SET due_ms=?2,attempts=attempts+?3 WHERE id=1 AND first_ms=?1",
        params![first, now_ms() + delay, delivered],
    )?;
    Ok(())
}

fn desktop_source_error(reader: &Reader) -> Option<&'static str> {
    if !cfg!(target_os = "macos")
        || !reader.database.ends_with(
            "Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite",
        )
    {
        return None;
    }
    match Command::new("/usr/bin/pgrep")
        .args(["-x", "WhatsApp"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
        .and_then(|status| status.code())
    {
        Some(0) => None,
        Some(1) => Some(DESKTOP_CLOSED_ERROR),
        _ => Some("Could not check whether WhatsApp Desktop is running"),
    }
}

pub fn serve(reader: &Reader, once: bool) -> Result<()> {
    let mut db = open(&db_path()?)?;
    if once {
        return cycle(&mut db, reader);
    }
    loop {
        if let Err(error) = cycle(&mut db, reader) {
            eprintln!("WhatsApp watcher cycle failed: {error}");
        }
        thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

        fn reader(&self) -> Reader<'_> {
            Reader {
                database: &self.messages,
                command: None,
            }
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
        let mut db = open(&fixture.state).unwrap();
        let mut args = fixture.args();
        let watch = create(&mut db, &fixture.reader(), &args, now).unwrap();
        assert!(watch.to_string().find("fixture-webhook").is_none());
        args.as_object_mut().unwrap().remove("webhookUrl");
        assert_eq!(
            watch["id"],
            create(&mut db, &fixture.reader(), &args, now).unwrap()["id"]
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

        let inline = scan_watches(&mut db, &fixture.reader(), now + 4_000, None).unwrap();
        let first = claim(&mut db, now + 4_000).unwrap().unwrap();
        assert_eq!(first.message_id, 3);
        let body = first.body(&fixture.reader(), &inline).unwrap();
        assert_eq!(body["key"], "123@lid:3");
        assert_eq!(body["latestTs"], "1790000002.000");
        assert_eq!(
            body["messagesText"],
            "Carlos: The rooftop is booked for Friday at 6."
        );
        finish(&mut db, &first, now + 4_000, Ok(())).unwrap();
        let same_time = claim(&mut db, now + 4_000).unwrap().unwrap();
        assert_eq!(same_time.message_id, 5);
        finish(&mut db, &same_time, now + 4_000, Ok(())).unwrap();
        assert!(claim(&mut db, now + 4_000).unwrap().is_none());

        // A restart sees a late sync within the replay window without re-enqueuing known IDs.
        drop(db);
        fixture.add(6, 1, now + 1_000, "late sync", false);
        let mut db = open(&fixture.state).unwrap();
        let last_ok = list(&db, None, now).unwrap()[0]["lastOkAt"].clone();
        let unavailable = "WhatsApp Desktop is closed; incoming messages are not syncing";
        scan_watches(&mut db, &fixture.reader(), now + 5_000, Some(unavailable)).unwrap();
        let degraded = &list(&db, None, now).unwrap()[0];
        assert_eq!(degraded["lastError"], unavailable);
        assert_eq!(degraded["lastOkAt"], last_ok);
        let late = claim(&mut db, now + 5_000).unwrap().unwrap();
        assert_eq!(late.message_id, 6);
        assert!(claim(&mut db, now + 5_000).unwrap().is_none());
        scan_watches(&mut db, &fixture.reader(), now + 6_000, None).unwrap();
        let rows = list(&db, Some(("test-environment", "test-thread")), now).unwrap();
        assert_eq!(rows[0]["wakes"], 2);
        assert_ne!(rows[0]["lastOkAt"], last_ok);
        assert_eq!(rows[0]["lastError"], Value::Null);
        assert!(
            list(&db, Some(("wrong-environment", "test-thread")), now)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn delivery_keeps_the_same_key_on_http_failure_and_ack_stops_a_claimed_retry() {
        let fixture = Fixture::new();
        let now = 1_790_000_000_000;
        let mut db = open(&fixture.state).unwrap();
        let watch = create(&mut db, &fixture.reader(), &fixture.args(), now).unwrap();
        let id = watch["id"].as_str().unwrap();
        fixture.add(1, 1, now + 1_000, "first", false);

        scan_watches(&mut db, &fixture.reader(), now + 2_000, None).unwrap();
        let first = claim(&mut db, now + 2_000).unwrap().unwrap();
        assert!(claim(&mut db, now + 2_000).unwrap().is_none());
        finish(
            &mut db,
            &first,
            now + 2_000,
            Err("T3 webhook returned HTTP 503".into()),
        )
        .unwrap();
        let retry = claim(&mut db, now + 12_000).unwrap().unwrap();
        let body = |d: &Delivery| d.body(&fixture.reader(), &InlineMessages::new()).unwrap();
        assert_eq!(body(&first)["deliveryKey"], body(&retry)["deliveryKey"]);
        finish(&mut db, &retry, now + 12_000, Ok(())).unwrap();
        let resend_at = now + 12_000 + ACK_INTERVAL_MS;
        let resend = claim(&mut db, resend_at).unwrap().unwrap();
        assert_ne!(body(&retry)["deliveryKey"], body(&resend)["deliveryKey"]);
        let result = ack(&mut db, id, &json!(["123@lid:1", "wrong@lid:1"])).unwrap();
        assert_eq!(
            result,
            json!({"acked":["123@lid:1"],"unknown":["wrong@lid:1"]})
        );
        finish(&mut db, &resend, resend_at, Ok(())).unwrap();
        assert!(
            claim(&mut db, resend_at + ACK_INTERVAL_MS)
                .unwrap()
                .is_none()
        );
        assert_eq!(list(&db, None, now).unwrap()[0]["errorCount"], 0);
    }
}
