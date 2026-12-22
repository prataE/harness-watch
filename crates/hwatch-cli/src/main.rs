mod shim;
use http_body_util::{BodyExt, Empty, Limited};
use hwatch_connectors::{ConnectorRegistry, InstallOptions, repair_agy};
use hwatch_hub::{DriftRepairHook, Hub, HubConfig, WatchClient};
use hwatch_platform::{
    DaemonHost, NativePlatform, PathsProvider, PlatformError, ProcessInspector, ProcessLiveness,
    SingletonGuard,
};
use hwatch_protocol::{AgentNode, HubRegistry, PROTOCOL_VERSION, WatchEvent, WatchEventKind};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{collections::BTreeMap, env, fs, io, path::PathBuf, sync::Arc, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn platform() -> Result<NativePlatform> {
    Ok(match env::var_os("HWATCH_HOME") {
        Some(home) => NativePlatform::from_home(Some(home.into()))?,
        None => NativePlatform::new()?,
    })
}
fn binary(p: &NativePlatform) -> PathBuf {
    p.shared_bin_dir()
        .join(format!("hwatch{}", env::consts::EXE_SUFFIX))
}

fn registry(p: &NativePlatform) -> Result<HubRegistry> {
    let r: HubRegistry = serde_json::from_slice(&fs::read(p.hub_registry_path())?)?;
    if r.protocol_version != PROTOCOL_VERSION {
        return Err("incompatible Hub protocol".into());
    }
    Ok(r)
}

fn install_lock(p: &NativePlatform) -> std::result::Result<Box<dyn SingletonGuard>, PlatformError> {
    let path = p.data_dir().join("install.lock");
    for _ in 0..10 {
        match p.acquire_singleton_lock(&path) {
            Err(PlatformError::AlreadyRunning) => std::thread::sleep(Duration::from_millis(50)),
            result => return result,
        }
    }
    p.acquire_singleton_lock(&path)
}

struct AgyRepair(Arc<NativePlatform>);
impl DriftRepairHook for AgyRepair {
    fn repair_if_needed(&self) -> io::Result<bool> {
        let p = self.0.as_ref();
        if !p.install_state_path().is_file() {
            return Ok(false);
        }
        let _guard = install_lock(p).map_err(io::Error::other)?;
        repair_agy(p, p, &binary(p))
    }
}

fn deploy(p: &NativePlatform, update: bool) -> Result<()> {
    let dest = binary(p);
    let source = env::current_exe()?;
    if dest.is_file()
        && (!update
            || fs::canonicalize(&source)? == fs::canonicalize(&dest)?
            || fs::read(&dest)? == fs::read(&source)?)
    {
        return Ok(());
    }
    fs::create_dir_all(p.shared_bin_dir())?;
    let tmp = tempfile::NamedTempFile::new_in(p.shared_bin_dir())?;
    fs::copy(source, tmp.path())?;
    if let Err(err) = tmp.persist(&dest) {
        if err.error.kind() != io::ErrorKind::PermissionDenied || !dest.is_file() {
            return Err(err.into());
        }
        // Running images may allow a rename but deny replacement.
        let previous = err.file.path().with_added_extension("old");
        fs::rename(&dest, &previous)?;
        if let Err(failure) = err.file.persist_noclobber(&dest) {
            fs::rename(&previous, &dest).map_err(|e| {
                io::Error::other(format!("restore {} failed: {e}", previous.display()))
            })?;
            return Err(failure.into());
        }
        let _ = fs::remove_file(previous);
    }
    Ok(())
}

fn install(p: &NativePlatform, args: &[String]) -> Result<()> {
    let registry = ConnectorRegistry::default();
    let c = registry
        .get(args.first().ok_or("missing provider")?)
        .ok_or("unsupported provider")?;
    validate(
        &args[1..],
        &["--uninstall", "--dry-run", "--enable-pre-tool-use"],
    )?;
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let opts = InstallOptions {
        uninstall: has("--uninstall"),
        enable_pre_tool_use: has("--enable-pre-tool-use"),
    };
    let dry = has("--dry-run");
    let _guard = if dry {
        None
    } else {
        fs::create_dir_all(p.data_dir())?;
        Some(install_lock(p)?)
    };
    if dry {
        println!("Dry run")
    }
    if !opts.uninstall {
        println!("Install/update {}", binary(p).display());
        if !dry {
            deploy(p, true)?;
        }
    }
    let plan = c.build_install_plan(p, p, &binary(p), &opts)?;
    for path in plan.changes() {
        println!("Update {}", path.display())
    }
    if !dry {
        plan.apply()?;
    }
    Ok(())
}

async fn snapshot(p: &NativePlatform) -> Result<WatchEvent> {
    let r = registry(p)?;
    if let Some(ns) = &r.pid_namespace
        && !ns.is_empty()
        && ns == &p.pid_namespace_id()
        && p.check_liveness(r.pid, None) == ProcessLiveness::Exited
    {
        return Err("daemon process exited".into());
    }
    let port = r.port;
    let stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    let (mut tx, conn) = http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(conn);
    let req = Request::get("/v1/snapshot")
        .header("Host", format!("127.0.0.1:{port}"))
        .body(Empty::<Bytes>::new())?;
    let res = tx.send_request(req).await?;
    if !res.status().is_success() {
        return Err("snapshot request failed".into());
    }
    let bytes = Limited::new(res.into_body(), 8 * 1024 * 1024)
        .collect()
        .await?
        .to_bytes();
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Default)]
struct DisplayTree(BTreeMap<String, AgentNode>);
impl DisplayTree {
    fn show(&mut self, event: WatchEvent, json: bool) -> Result<()> {
        if json {
            println!("{}", serde_json::to_string(&event)?);
            return Ok(());
        }
        use WatchEventKind::*;
        match event.kind {
            Snapshot { nodes } => self.0 = nodes.into_iter().map(|n| (n.id.clone(), n)).collect(),
            NodeUpdated { node, .. } | SubagentSpawned { child: node, .. } => {
                self.0.insert(node.id.clone(), node);
            }
            NodeRemoved { node_id, .. } => {
                self.0.remove(&node_id);
            }
            _ => {}
        }
        println!(
            "#{} global={} stale={}",
            event.seq,
            serde_json::to_value(event.global_state)?,
            event.global_stale
        );
        for node in self.0.values() {
            let parent = node.parent_id.as_ref().or(node.root_id.as_ref());
            let prefix = parent.map(|id| format!("{id:?} -> ")).unwrap_or_default();
            println!(
                "{prefix}{:?} {} {} stale={}",
                node.id,
                node.provider,
                serde_json::to_value(node.state)?,
                node.stale
            );
        }
        Ok(())
    }
}

fn validate(args: &[String], allowed: &[&str]) -> Result<()> {
    for arg in args {
        if !allowed.contains(&arg.as_str()) {
            return Err(format!("unexpected option: {arg}").into());
        }
    }
    Ok(())
}
async fn run(cmd: &str, args: &[String], p: Arc<NativePlatform>) -> Result<()> {
    let json = args.iter().any(|s| s == "--json");
    if cmd != "daemon" {
        validate(args, &["--json"])?;
    }
    let mut tree = DisplayTree::default();
    match cmd {
        "daemon" => {
            let mut config = HubConfig::default();
            let mut iter = args.iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--foreground" => {}
                    "--keep-alive" => config.keep_alive = true,
                    "--port" => config.port = iter.next().ok_or("missing port")?.parse()?,
                    _ => return Err("unexpected daemon option".into()),
                }
            }
            config.repair_hooks.push(Arc::new(AgyRepair(p.clone())));
            let stop = p.install_shutdown_signal()?;
            let hub = Hub::start(p, config).await?;
            println!("http://127.0.0.1:{}", hub.registry.port);
            let shutdown = async {
                while stop.try_recv().is_err() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            tokio::select! {
                result = hub.wait() => result?,
                _ = shutdown => {}
            }
        }
        "ensure-daemon" => {
            deploy(&p, false)?;
            let r = WatchClient::ensure_daemon(p.as_ref()).await?;
            if json {
                println!("{}", serde_json::to_string(&r)?)
            } else {
                println!("http://127.0.0.1:{}", r.port)
            }
        }
        "watch" => {
            deploy(&p, false)?;
            let mut client = WatchClient::connect_with(p).await?;
            loop {
                tree.show(client.next_event().await?, json)?;
            }
        }
        "status" => {
            let event = tokio::time::timeout(Duration::from_secs(2), snapshot(&p))
                .await
                .map_err(|_| "Hub 未运行或不可用（连接超时）")?
                .map_err(|e| format!("Hub 未运行或不可用（{e}）"))?;
            tree.show(event, json)?;
        }
        _ => return Err("usage: hwatch daemon|ensure-daemon|watch|status|shim|install".into()),
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let Some((cmd, rest)) = args.split_first() else {
        return Err("expected a subcommand".into());
    };
    if cmd == "shim" {
        shim::entry(rest);
        return Ok(());
    }
    let p = platform()?;
    if cmd == "install" {
        return install(&p, rest);
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run(cmd, rest, Arc::new(p)))
}
