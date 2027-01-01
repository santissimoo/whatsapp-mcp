use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value as Sql};
use serde_json::{Value, json};
use std::{
    env, fs,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub fn open(path: &Path) -> Result<Connection, String> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("Cannot open WhatsApp database: {e}. Check that WhatsApp Desktop is installed and logged in, the database path is correct, and macOS permits the launching app/helper to read it."))?;
    db.busy_timeout(Duration::from_millis(1500))
        .map_err(|e| e.to_string())?;
    db.execute_batch(
        "PRAGMA query_only=ON; PRAGMA cache_size=-256; PRAGMA mmap_size=0; PRAGMA temp_store=FILE;",
    )
    .map_err(|e| e.to_string())?;
    let start = Instant::now();
    db.progress_handler(1000, Some(move || start.elapsed() > Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    Ok(db)
}

pub fn db_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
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

pub fn open_watch(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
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
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

pub fn sql(db: &Connection, args: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let sql = args["sql"].as_str().ok_or("Expected SQL")?;
    if args["batch"] == true {
        db.execute_batch(sql)?;
        return Ok(Value::Null);
    }
    let params = args["params"]
        .as_array()
        .ok_or("Expected parameters")?
        .iter()
        .map(|v| match v {
            Value::Null => Ok(Sql::Null),
            Value::Bool(b) => Ok(Sql::Integer(i64::from(*b))),
            Value::String(s) => Ok(Sql::Text(s.clone())),
            Value::Number(n) => n
                .as_i64()
                .map(Sql::Integer)
                .or_else(|| n.as_f64().map(Sql::Real))
                .ok_or("Invalid number"),
            _ => Err("Invalid SQL parameter"),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut stmt = db.prepare(sql)?;
    if stmt.column_count() == 0 {
        return Ok(json!(stmt.execute(params_from_iter(params))?));
    }
    let names: Vec<_> = stmt.column_names().into_iter().map(str::to_owned).collect();
    let mut rows = stmt.query(params_from_iter(params))?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let mut object = serde_json::Map::new();
        for (i, name) in names.iter().enumerate() {
            use rusqlite::types::ValueRef;
            let value = match row.get_ref(i)? {
                ValueRef::Null | ValueRef::Blob(_) => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(n) => json!(n),
                ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
            };
            object.insert(name.clone(), value);
        }
        result.push(Value::Object(object));
    }
    Ok(Value::Array(result))
}

#[cfg(test)]
mod tests {
    #[test]
    fn connection_rejects_writes() {
        let path = std::env::temp_dir().join(format!(
            "whatsapp-mcp-readonly-{}.sqlite",
            std::process::id()
        ));
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("CREATE TABLE test(id INTEGER)", [])
            .unwrap();
        let db = super::open(&path).unwrap();
        assert!(db.execute("INSERT INTO test VALUES(1)", []).is_err());
        db.execute_batch("PRAGMA query_only=OFF").unwrap();
        assert!(db.execute("INSERT INTO test VALUES(1)", []).is_err());
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}
