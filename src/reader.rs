use serde_json::{Value, json};
use std::{
    env,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub struct Reader<'a> {
    pub database: &'a Path,
    pub command: Option<PathBuf>,
}

impl<'a> Reader<'a> {
    pub fn new(database: &'a Path) -> Result<Self, String> {
        let command = env::var_os("WHATSAPP_WATCH_READER").map(PathBuf::from);
        if command.as_ref().is_some_and(|path| !path.is_absolute()) {
            return Err("WHATSAPP_WATCH_READER must be an absolute path".into());
        }
        Ok(Self { database, command })
    }

    pub fn call(&self, name: &str, args: &Value) -> Result<(Value, bool), String> {
        if let Some(command) = &self.command {
            let mut child = Command::new(command)
                .env_remove("WHATSAPP_WATCH_READER")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Cannot start the WhatsApp reader: {e}"))?;
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}});
            let written = writeln!(child.stdin.take().unwrap(), "{request}");
            let output = child.wait_with_output().map_err(|e| e.to_string())?;
            if written.is_err() || !output.status.success() {
                return Err("The WhatsApp reader did not complete its request".into());
            }
            let reply: Value = serde_json::from_slice(&output.stdout)
                .map_err(|_| "Invalid response from the WhatsApp reader")?;
            let result = &reply["result"];
            let payload = &result["structuredContent"];
            if !payload.is_object() {
                return Err("The WhatsApp reader returned no structured result".into());
            }
            return Ok((payload.clone(), result["isError"] == true));
        }

        let mut payload = if name == "send_message" {
            crate::send::call(self.database, args)
        } else {
            crate::store::call(self.database, name, args)
        }?;
        if name == "whatsapp_status" {
            payload
                .as_object_mut()
                .unwrap()
                .extend(crate::send::status().as_object().unwrap().clone());
        }
        let failed = name == "send_message" && payload["accepted"] != true;
        Ok((payload, failed))
    }

    pub fn read(&self, name: &str, args: &Value) -> Result<Value, String> {
        let (value, failed) = self.call(name, args)?;
        if failed {
            return Err(value["error"]
                .as_str()
                .unwrap_or("The WhatsApp reader failed")
                .into());
        }
        Ok(value)
    }
}
