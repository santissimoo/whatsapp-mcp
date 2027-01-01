mod http;
mod platform;
mod store;
#[cfg(test)]
mod watch_tests;
use platform::Host;
use std::{
    env,
    io::{self, BufRead, Read, Write},
    path::PathBuf,
};

const MAX_REQUEST: u64 = 64 * 1024;

fn core_failure(request: &[u8]) -> Option<serde_json::Value> {
    let parsed = serde_json::from_slice::<serde_json::Value>(request).ok();
    let id = parsed.as_ref()?.get("id")?;
    let id = if id.is_string() || id.is_number() {
        id.clone()
    } else {
        serde_json::Value::Null
    };
    Some(serde_json::json!({
        "jsonrpc":"2.0",
        "id":id,
        "error":{"code":-32603,"message":"WhatsApp core failed. Inspect the chat before retrying a send."}
    }))
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args == ["--help"] {
        println!(
            "whatsapp-mcp [--status | --version | --serve | --watch-service | --watch-once | --executor-paths]\nDefault: MCP over stdin/stdout. WHATSAPP_CHAT_DB overrides the local database path.\n--serve: authenticated HTTP on 127.0.0.1:4320/whatsapp/mcp (WHATSAPP_MCP_PORT, WHATSAPP_MCP_TOKEN_FILE).\n--watch-service: deliver T3 events from the shared watch database (WHATSAPP_WATCH_DB)."
        );
        return Ok(());
    }
    if args == ["--version"] {
        println!("whatsapp-mcp {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let path = match env::var_os("WHATSAPP_CHAT_DB") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME").ok_or("HOME or WHATSAPP_CHAT_DB must be set")?)
            .join("Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage.sqlite"),
    };
    let mut host = Host::new(&path)?;
    let executor_paths = match args.as_slice() {
        [arg] if arg == "--serve" => return Ok(http::serve(path)?),
        [arg] if arg == "--status" => {
            println!("{}", host.run("status", b"{}")?.ok_or("Missing status")?);
            return Ok(());
        }
        [arg] if arg == "--watch-service" || arg == "--watch-once" => {
            loop {
                let result = host.run("cycle", b"{}");
                if arg == "--watch-once" {
                    result?;
                    return Ok(());
                }
                if let Err(error) = result {
                    eprintln!("WhatsApp watcher cycle failed: {error}");
                }
                std::thread::sleep(std::time::Duration::from_secs(10));
            }
        }
        [arg] if arg == "--executor-paths" => true,
        [] => false,
        _ => return Err(
            "Expected --serve, --status, --version, --watch-service, --watch-once, --executor-paths, --help, or no arguments"
                .into(),
        ),
    };
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::with_capacity(4096);
    loop {
        line.clear();
        if input
            .by_ref()
            .take(MAX_REQUEST + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.len() as u64 > MAX_REQUEST {
            return Err("MCP request exceeds 64 KiB; closing input".into());
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let response = match host.run(if executor_paths { "executor" } else { "rpc" }, &line) {
            Ok(reply) => reply,
            Err(error) => {
                if let Some(reply) = core_failure(&line) {
                    serde_json::to_writer(&mut output, &reply)?;
                    output.write_all(b"\n")?;
                    output.flush()?;
                }
                return Err(error);
            }
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
