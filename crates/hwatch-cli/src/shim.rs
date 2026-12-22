use super::*;
use hwatch_connectors::{ParseContext, chain_command};
use hwatch_platform::ProcessInspector;
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpStream},
    process::Stdio,
    sync::mpsc,
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

fn input() -> Option<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .spawn(move || {
            let mut buf = Vec::new();
            if io::stdin().read_to_end(&mut buf).is_ok() {
                let _ = tx.send(buf);
            }
        })
        .ok()?;
    rx.recv_timeout(Duration::from_millis(100)).ok()
}

fn deliver(p: &NativePlatform, registry: HubRegistry, args: &[String], bytes: &[u8]) -> Option<()> {
    let connectors = ConnectorRegistry::default();
    let adapter = connectors.get(args.first()?)?;
    let raw = std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()?;
    let process = p
        .current_ancestry(6)
        .into_iter()
        .find(|p| matches!(p.name.to_ascii_lowercase().as_str(), "agy" | "agy.exe"));
    let ctx = ParseContext {
        host: p.host_name(),
        observed_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis() as u64,
        pid_namespace: process.as_ref().map(|_| p.pid_namespace_id()),
        process,
    };
    let signals = match args.get(1)?.as_str() {
        "hook" => adapter.parse_hook(args.get(2).map(String::as_str), raw, &ctx),
        "statusline" => adapter.parse_statusline(raw, &ctx),
        _ => return None,
    }
    .ok()?;
    let deadline = Instant::now() + Duration::from_millis(50);
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    };
    for signal in signals {
        let body = serde_json::to_string(&signal).ok()?;
        let port = registry.port;
        let request = format!(
            "POST /v1/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut socket =
            TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), remaining()?).ok()?;
        let mut pending = request.as_bytes();
        while !pending.is_empty() {
            socket.set_write_timeout(Some(remaining()?)).ok()?;
            let n = socket.write(pending).ok()?;
            if n == 0 {
                return None;
            }
            pending = &pending[n..];
        }
        socket.set_read_timeout(Some(remaining()?)).ok()?;
        let _ = socket.read(&mut [0u8; 1]);
    }
    Some(())
}

fn run(args: &[String]) -> Option<()> {
    let p = platform().ok()?;
    let hub = registry(&p).ok();
    if args.get(1)? == "hook" && hub.is_none() {
        return None;
    }
    let bytes = input()?;
    if let Some(hub) = hub {
        let _ = deliver(&p, hub, args, &bytes);
    }
    if args.get(1)? != "statusline"
        || args.get(2)? != "--chain-profile"
        || env::var_os("HWATCH_CHAIN_ACTIVE").is_some()
    {
        return None;
    }
    let cmd = chain_command(&p, args.get(3)?).ok()??;
    let mut child = p
        .statusline_command(&cmd)
        .env("HWATCH_CHAIN_ACTIVE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&bytes);
    }
    let _ = child.wait();
    Some(())
}

pub fn entry(args: &[String]) {
    let _ = run(args);
    if args.get(1).is_some_and(|s| s == "hook") {
        let _ = io::stdout().write_all(b"{}");
    }
}
