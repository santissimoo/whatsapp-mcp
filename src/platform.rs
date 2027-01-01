use crate::store;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    env,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    slice,
    time::{SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub struct Host<'a> {
    database: &'a Path,
    watch_path: Option<PathBuf>,
    reader: Option<PathBuf>,
    chat: Option<Connection>,
    watches: Option<Connection>,
    buffer: Vec<u8>,
}

impl<'a> Host<'a> {
    pub fn new(database: &'a Path) -> Result<Self> {
        let reader = env::var_os("WHATSAPP_WATCH_READER").map(PathBuf::from);
        if reader.as_ref().is_some_and(|path| !path.is_absolute()) {
            return Err("WHATSAPP_WATCH_READER must be an absolute path".into());
        }
        Ok(Self {
            database,
            reader,
            watch_path: None,
            chat: None,
            watches: None,
            buffer: Vec::new(),
        })
    }

    #[cfg(test)]
    pub fn fixture(database: &'a Path, state: &Path) -> Self {
        Self {
            watch_path: Some(state.to_owned()),
            reader: None,
            ..Self::new(database).unwrap()
        }
    }

    pub fn run(&mut self, mode: &str, input: &[u8]) -> Result<Option<Value>> {
        self.buffer.clear();
        // This synchronous call lends the host exclusively to Blood. It passes the
        // handle back only to the three callbacks below, on this thread.
        if unsafe { blood_thread_enter() } != 0 {
            return Err("Cannot attach Blood runtime".into());
        }
        let ok = unsafe {
            wa_run(
                self as *mut _ as u64,
                mode.as_ptr(),
                mode.len(),
                input.as_ptr(),
                input.len(),
            )
        };
        let trap = unsafe { blood_last_trap_code() };
        unsafe { blood_thread_leave() };
        self.chat = None;
        self.watches = None;
        if trap != 0 || ok != 1 {
            return Err(
                format!("Blood core failed ({trap}); inspect chat before retrying a send").into(),
            );
        }
        let response: Value = serde_json::from_slice(&self.buffer)?;
        self.buffer = Vec::new();
        if let Some(error) = response["failure"].as_str() {
            return Err(error.to_owned().into());
        }
        Ok(response.get("reply").filter(|v| !v.is_null()).cloned())
    }

    fn call(&mut self, op: &[u8], data: &[u8]) -> Result<Value> {
        let args: Value = serde_json::from_slice(data)?;
        match op {
            b"info" => Ok(json!({"database":self.database,"reader":self.reader.is_some()})),
            b"icon" => Ok(json!(include_str!("../assets/whatsapp-dark.data-uri"))),
            b"now" => Ok(json!(
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64
            )),
            b"desktop" => {
                if !cfg!(target_os = "macos") || !self.database.ends_with(
                    "Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite",
                ) {
                    return Ok(json!(0));
                }
                Ok(json!(
                    Command::new("/usr/bin/pgrep")
                        .args(["-x", "WhatsApp"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .ok()
                        .and_then(|s| s.code())
                ))
            }
            b"open_chat" => {
                self.chat = Some(store::open(self.database)?);
                Ok(Value::Null)
            }
            b"chat" => store::sql(self.chat.as_ref().ok_or("No chat connection")?, &args),
            b"state" => {
                if self.watches.is_none() {
                    let path = match &self.watch_path {
                        Some(p) => p.clone(),
                        None => store::db_path()?,
                    };
                    self.watches = Some(store::open_watch(&path)?);
                }
                store::sql(self.watches.as_ref().unwrap(), &args)
            }
            b"reader" => {
                let path = self.reader.as_ref().ok_or("Missing reader")?;
                process(
                    Command::new(path).env_remove("WHATSAPP_WATCH_READER"),
                    &args,
                )
            }
            b"status" | b"send" => {
                let helper = match env::var_os("WHATSAPP_SEND_HELPER") {
                    Some(path) => PathBuf::from(path),
                    None => env::current_exe()?.with_file_name("whatsapp-send"),
                };
                if !helper.is_absolute() {
                    return Err("WHATSAPP_SEND_HELPER must be an absolute path".into());
                }
                let child = match spawn(Command::new(helper).arg(std::str::from_utf8(op)?)) {
                    Err(e) if op == b"send" => return Ok(json!({"spawn_error":e.to_string()})),
                    other => other?,
                };
                communicate(child, &args)
            }
            b"post" => process(
                Command::new("/usr/bin/curl").args([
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
                ]),
                &args,
            ),
            _ => Err("Unknown platform operation".into()),
        }
    }
}

fn process(command: &mut Command, input: &Value) -> Result<Value> {
    communicate(spawn(command)?, input)
}

fn spawn(command: &mut Command) -> std::io::Result<std::process::Child> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

fn communicate(mut child: std::process::Child, input: &Value) -> Result<Value> {
    let written = child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_str().unwrap_or_default().as_bytes());
    let output = child.wait_with_output()?;
    Ok(
        json!({"ok":written.is_ok() && output.status.success(),"stdout":String::from_utf8_lossy(&output.stdout)}),
    )
}

unsafe extern "C" {
    fn wa_run(
        ctx: u64,
        mode: *const u8,
        mode_len: usize,
        input: *const u8,
        input_len: usize,
    ) -> i32;
    fn blood_thread_enter() -> i32;
    fn blood_thread_leave();
    fn blood_last_trap_code() -> i32;
}

#[unsafe(no_mangle)]
unsafe extern "C" fn wa_call(
    ctx: u64,
    op: *const u8,
    n: usize,
    data: *const u8,
    len: usize,
) -> u64 {
    let host = unsafe { &mut *(ctx as *mut Host<'_>) };
    let result = unsafe {
        host.call(
            slice::from_raw_parts(op, n),
            slice::from_raw_parts(data, len),
        )
    };
    host.buffer = match result {
        Ok(value) => json!({"value":value}),
        Err(error) => json!({"error":error.to_string()}),
    }
    .to_string()
    .into_bytes();
    host.buffer.len() as u64
}

#[unsafe(no_mangle)]
unsafe extern "C" fn wa_copy(ctx: u64, out: *mut u8, len: usize) {
    let host = unsafe { &mut *(ctx as *mut Host<'_>) };
    if len == host.buffer.len() {
        unsafe { slice::from_raw_parts_mut(out, len) }.copy_from_slice(&host.buffer)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn wa_reply(ctx: u64, data: *const u8, len: usize) {
    let host = unsafe { &mut *(ctx as *mut Host<'_>) };
    host.buffer = unsafe { slice::from_raw_parts(data, len) }.to_vec();
}
