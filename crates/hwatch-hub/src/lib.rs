//! Loopback event hub and managed client for normalized observations.
mod client;
mod drift;
mod routes;
pub use client::WatchClient;
pub use drift::{DriftController, DriftRepairHook};

use hwatch_core::{Engine, EngineConfig, timestamp};
use hwatch_platform::{
    DaemonHost, LocalTransport, PathsProvider, PlatformError, ProcessInspector, SingletonGuard,
    TransportEndpoint, atomic_write,
};
use hwatch_protocol::*;
use std::{
    fs, io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpListener,
    sync::{broadcast, oneshot, watch},
    task::JoinHandle,
    time::{self, Instant},
};
use uuid::Uuid;

pub trait HubPlatform: DaemonHost + LocalTransport + PathsProvider + ProcessInspector {}
impl<T: DaemonHost + LocalTransport + PathsProvider + ProcessInspector> HubPlatform for T {}

pub struct HubConfig {
    pub port: u16,
    pub engine: EngineConfig,
    pub keep_alive: bool,
    pub idle_shutdown_ms: u64,
    pub reconcile_interval_ms: u64,
    pub repair_interval_ms: u64,
    pub repair_hooks: Vec<Arc<dyn DriftRepairHook>>,
}
impl Default for HubConfig {
    fn default() -> Self {
        Self {
            port: 0,
            engine: EngineConfig::default(),
            keep_alive: false,
            idle_shutdown_ms: 60_000,
            reconcile_interval_ms: 5000,
            repair_interval_ms: 5000,
            repair_hooks: Vec::new(),
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// Keep the guard until after unlinking the registry, even on task cancellation.
struct Registration {
    path: PathBuf,
    _lock: Box<dyn SingletonGuard>,
}
impl Drop for Registration {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct Shared {
    registry: HubRegistry,
    started: Instant,
    engine: Mutex<Engine>,
    events: broadcast::Sender<Arc<WatchEvent>>,
    audience: Mutex<Audience>,
    stopping: watch::Sender<bool>,
}

#[derive(Default)]
struct Audience {
    count: usize,
    empty_since: Option<Instant>,
}

impl Shared {
    fn update(&self, f: impl FnOnce(&mut Engine) -> Vec<WatchEvent>) {
        let mut engine = self.engine.lock().unwrap();
        for event in f(&mut engine) {
            let _ = self.events.send(Arc::new(event));
        }
    }

    fn shutdown_if_idle(&self, idle_ms: u64) -> bool {
        let audience = self.audience.lock().unwrap();
        if audience.count == 0
            && audience.empty_since.unwrap_or(self.started).elapsed()
                >= Duration::from_millis(idle_ms)
        {
            self.stopping.send_replace(true);
            return true;
        }
        false
    }
}

/// Dropping this handle requests graceful shutdown. Use wait() for daemon mode.
pub struct Hub {
    pub registry: HubRegistry,
    shutdown: oneshot::Sender<()>,
    server: JoinHandle<io::Result<()>>,
}

impl Hub {
    pub async fn start(
        platform: Arc<dyn HubPlatform>,
        config: HubConfig,
    ) -> Result<Self, PlatformError> {
        fs::create_dir_all(platform.data_dir())?;
        let lock = platform.acquire_singleton_lock(&platform.daemon_lock_path())?;
        let TransportEndpoint::Tcp(mut addr) = platform.default_bind_addr() else {
            return Err(io::Error::from(io::ErrorKind::Unsupported).into());
        };
        if addr.ip() != std::net::Ipv4Addr::LOCALHOST {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        addr.set_port(config.port);
        let listener = TcpListener::bind(addr).await?;
        let registry = HubRegistry {
            schema_version: SCHEMA_VERSION,
            protocol_version: PROTOCOL_VERSION,
            binary_version: env!("CARGO_PKG_VERSION").into(),
            instance_id: Uuid::new_v4().to_string(),
            pid: std::process::id(),
            pid_namespace: Some(platform.pid_namespace_id()).filter(|id| !id.is_empty()),
            host: addr.ip().to_string(),
            port: listener.local_addr()?.port(),
            started_at: timestamp(now_ms()),
        };
        let path = platform.hub_registry_path();
        atomic_write(
            &path,
            &serde_json::to_vec(&registry).map_err(io::Error::other)?,
        )?;
        let registration = Registration { path, _lock: lock };
        let shared = Arc::new(Shared {
            registry: registry.clone(),
            started: Instant::now(),
            engine: Mutex::new(Engine::new(config.engine.clone())),
            events: broadcast::channel(256).0,
            audience: Mutex::default(),
            stopping: watch::channel(false).0,
        });
        let (shutdown, stop) = oneshot::channel();
        let server = tokio::spawn(async move {
            let _registration = registration;
            let router = routes::router(shared.clone());
            let mut stopping = shared.stopping.subscribe();
            let serve = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stopping.wait_for(|v| *v).await;
                })
                .into_future();
            let maintain = maintain(shared.clone(), platform, config, stop);
            tokio::pin!(serve, maintain);
            tokio::select! {
                result = &mut serve => { shared.stopping.send_replace(true); result }
                () = &mut maintain => {
                    shared.stopping.send_replace(true);
                    time::timeout(Duration::from_secs(2), serve).await?
                }
            }
        });
        Ok(Self {
            registry,
            shutdown,
            server,
        })
    }

    pub async fn shutdown(self) -> io::Result<()> {
        let _ = self.shutdown.send(());
        self.server.await?
    }
    pub async fn wait(self) -> io::Result<()> {
        self.server.await?
    }
}

async fn maintain(
    shared: Arc<Shared>,
    platform: Arc<dyn HubPlatform>,
    config: HubConfig,
    mut stop: oneshot::Receiver<()>,
) {
    let mut tick = time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut last_check = Instant::now();
    let mut last_repair = None::<Instant>;
    let mut controllers: Vec<_> = config
        .repair_hooks
        .into_iter()
        .map(|h| (h, DriftController::default()))
        .collect();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = tick.tick() => {}
        }
        if !config.keep_alive && shared.shutdown_if_idle(config.idle_shutdown_ms) {
            break;
        }
        if last_check.elapsed() >= Duration::from_millis(config.reconcile_interval_ms) {
            shared.update(|e| e.reconcile(now_ms(), platform.as_ref()));
            last_check = Instant::now();
        } else {
            shared.update(|e| e.tick(now_ms()));
        }
        if !controllers.is_empty()
            && last_repair
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(config.repair_interval_ms))
        {
            let elapsed = shared.started.elapsed().as_millis() as u64;
            let task = tokio::task::spawn_blocking(move || {
                for (hook, controller) in &mut controllers {
                    if let Err(err) = controller.poll(elapsed, hook.as_ref()) {
                        eprintln!("hwatch: repair check failed ({:?})", err.kind());
                    }
                }
                controllers
            });
            controllers = task.await.unwrap_or_default();
            last_repair = Some(Instant::now());
        }
    }
}
