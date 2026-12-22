use http_body_util::{BodyExt, Full};
use hwatch_hub::*;
use hwatch_platform::{
    PathsProvider, PlatformError, ProcessLiveness, atomic_write, mock::MockPlatform,
};
use hwatch_protocol::*;
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    client::conn::http1,
};
use hyper_util::rt::TokioIo;
use std::{
    fs, io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};
const LIMIT: Duration = Duration::from_secs(4);

fn fixture() -> (tempfile::TempDir, Arc<MockPlatform>) {
    let dir = tempfile::tempdir().unwrap();
    let platform = Arc::new(MockPlatform::new(dir.path()));
    (dir, platform)
}

async fn request(port: u16, path: &str, body: Option<Vec<u8>>) -> Response<Incoming> {
    let socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (mut tx, conn) = http1::handshake(TokioIo::new(socket)).await.unwrap();
    tokio::spawn(conn);
    let req = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(path)
        .header("Host", format!("127.0.0.1:{port}"))
        .header("Content-Type", "application/json")
        .header("Origin", "https://example.test")
        .body(Full::new(Bytes::from(body.unwrap_or_default())))
        .unwrap();
    timeout(LIMIT, tx.send_request(req)).await.unwrap().unwrap()
}

async fn get(port: u16, path: &str) -> Bytes {
    let r = request(port, path, None).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
    r.into_body().collect().await.unwrap().to_bytes()
}
async fn ingest(port: u16) {
    let body = serde_json::json!({
        "schema_version":1,"provider":"test","source":"hook","session_id":"root","host":"test",
        "observed_at_ms":1,"pid_namespace":"mock:local","pid":44,"kind":{"type":"turn_started"}
    });
    let r = request(port, "/v1/events", Some(body.to_string().into_bytes())).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert!(!r.headers().contains_key("access-control-allow-origin"));
}

async fn next_sse(body: &mut Incoming, pending: &mut String) -> WatchEvent {
    timeout(LIMIT, async {
        loop {
            if let Some(end) = pending.find("\n\n") {
                let event: String = pending.drain(..end + 2).collect();
                return serde_json::from_str(event.strip_prefix("data:").unwrap().trim()).unwrap();
            }
            let frame = body.frame().await.unwrap().unwrap().into_data().unwrap();
            pending.push_str(std::str::from_utf8(&frame).unwrap());
        }
    })
    .await
    .unwrap()
}
async fn next_ws(client: &mut WatchClient) -> WatchEvent {
    timeout(LIMIT, client.next_event()).await.unwrap().unwrap()
}

#[tokio::test]
async fn registry_singleton_snapshot_and_both_transports() {
    let (_dir, p) = fixture();
    let hub = Hub::start(p.clone(), HubConfig::default()).await.unwrap();
    let port = hub.registry.port;
    assert_ne!(port, 0);
    let file: HubRegistry =
        serde_json::from_slice(&fs::read(p.hub_registry_path()).unwrap()).unwrap();
    assert_eq!(file, hub.registry);
    assert!(matches!(
        Hub::start(p.clone(), HubConfig::default()).await,
        Err(PlatformError::AlreadyRunning)
    ));
    let mut ws = WatchClient::connect_with(p.clone()).await.unwrap();
    let mut sse = request(port, "/v1/stream", None).await;
    assert_eq!(sse.headers()["content-type"], "text/event-stream");
    assert_eq!(sse.headers()["access-control-allow-origin"], "*");
    let mut pending = String::new();
    let first = next_ws(&mut ws).await;
    assert!(matches!(&first.kind,WatchEventKind::Snapshot{nodes} if nodes.is_empty()));
    assert!(matches!(
        next_sse(sse.body_mut(), &mut pending).await.kind,
        WatchEventKind::Snapshot { .. }
    ));
    let health: HealthResponse = serde_json::from_slice(&get(port, "/healthz").await).unwrap();
    assert_eq!(health.subscriber_count, 2);
    assert_eq!(health.instance_id, file.instance_id);
    ingest(port).await;
    let delta = next_ws(&mut ws).await;
    assert_eq!(next_sse(sse.body_mut(), &mut pending).await, delta);
    assert_eq!(delta.seq, first.seq + 1);
    assert!(matches!(delta.kind, WatchEventKind::NodeUpdated { .. }));
    let current: WatchEvent = serde_json::from_slice(&get(port, "/v1/snapshot").await).unwrap();
    assert_eq!(current.seq, delta.seq);
    assert_eq!(current.global_state, AgentState::Thinking);
    assert!(matches!(current.kind,WatchEventKind::Snapshot{nodes} if nodes.len()==1));
    assert!(p.spawns.lock().unwrap().is_empty());
    hub.shutdown().await.unwrap();
    assert!(!p.hub_registry_path().exists());
    let second = Hub::start(
        p,
        HubConfig {
            port,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(second.registry.port, port);
    second.shutdown().await.unwrap();
}

#[tokio::test]
async fn idle_grace_begins_after_last_disconnect() {
    let (_dir, p) = fixture();
    let hub = Hub::start(
        p.clone(),
        HubConfig {
            idle_shutdown_ms: 180,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let a = WatchClient::connect_with(p.clone()).await.unwrap();
    let b = WatchClient::connect_with(p.clone()).await.unwrap();
    drop(a);
    sleep(Duration::from_millis(260)).await;
    assert!(p.hub_registry_path().exists());
    drop(b);
    let start = tokio::time::Instant::now();
    timeout(LIMIT, hub.wait()).await.unwrap().unwrap();
    assert!(start.elapsed() >= Duration::from_millis(170));
    assert!(!p.hub_registry_path().exists());
}

#[tokio::test]
async fn client_requests_daemon_and_resubscribes_after_replacement() {
    let (_dir, p) = fixture();
    let task = tokio::spawn(WatchClient::connect_with(p.clone()));
    timeout(LIMIT, async {
        while p.spawns.lock().unwrap().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let hub = Hub::start(p.clone(), HubConfig::default()).await.unwrap();
    let mut client = task.await.unwrap().unwrap();
    assert_eq!(client.registry(), &hub.registry);
    assert_eq!(p.spawns.lock().unwrap()[0].args, ["daemon"]);
    assert!(matches!(
        next_ws(&mut client).await.kind,
        WatchEventKind::Snapshot { .. }
    ));
    hub.shutdown().await.unwrap();
    let second = Hub::start(p.clone(), HubConfig::default()).await.unwrap();
    ingest(second.registry.port).await;
    let snapshot = next_ws(&mut client).await;
    assert_eq!(client.registry(), &second.registry);
    assert!(matches!(snapshot.kind,WatchEventKind::Snapshot{nodes} if nodes.len()==1));
    assert_eq!(p.spawns.lock().unwrap().len(), 1);
    second.shutdown().await.unwrap();
}

#[tokio::test]
async fn restricted_job_is_visible_and_lost_daemon_is_relaunched() {
    let (_dir, mut p) = fixture();
    let mock = Arc::get_mut(&mut p).unwrap();
    mock.detached_from_job = false;
    mock.spawn_pid = std::process::id();
    let launch = |count| {
        let p = p.clone();
        async move {
            timeout(LIMIT, async {
                while p.spawns.lock().unwrap().len() < count {
                    sleep(Duration::from_millis(10)).await;
                }
                Hub::start(p.clone(), HubConfig::default()).await.unwrap()
            })
            .await
            .unwrap()
        }
    };
    let (client_result, hub) = tokio::join!(WatchClient::connect_with(p.clone()), launch(1));
    let mut client = client_result.unwrap();
    assert_eq!(client.hub_detached_from_job(), Some(false));
    assert!(matches!(
        next_ws(&mut client).await.kind,
        WatchEventKind::Snapshot { .. }
    ));
    let peer = WatchClient::connect_with(p.clone()).await.unwrap();
    assert_eq!(peer.hub_detached_from_job(), None);
    hub.shutdown().await.unwrap();
    let (event, replacement) = tokio::join!(next_ws(&mut client), launch(2));
    assert!(matches!(event.kind, WatchEventKind::Snapshot { .. }));
    assert_eq!(client.registry(), &replacement.registry);
    assert_eq!(client.hub_detached_from_job(), Some(false));
    replacement.shutdown().await.unwrap();
}

#[tokio::test]
async fn initial_connect_rediscovers_after_health_succeeds_but_upgrade_fails() {
    use axum::{Json, Router, routing::get};
    let (_dir, p) = fixture();
    let hub = Hub::start(p.clone(), HubConfig::default()).await.unwrap();
    let path = p.hub_registry_path();
    let replacement = fs::read(&path).unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let mut retiring = hub.registry.clone();
    retiring.port = listener.local_addr().unwrap().port();
    retiring.instance_id = "retiring".into();
    atomic_write(&path, &serde_json::to_vec(&retiring).unwrap()).unwrap();
    let routes = Router::new()
        .route(
            "/healthz",
            get(|| async {
                Json(HealthResponse {
                    protocol_version: PROTOCOL_VERSION,
                    binary_version: "test".into(),
                    instance_id: "retiring".into(),
                    uptime_ms: 1,
                    node_count: 0,
                    subscriber_count: 0,
                })
            }),
        )
        .route(
            "/v1/ws",
            get(move || async move {
                // The replacement publishes its registry between the probe and subscription.
                atomic_write(&path, &replacement).unwrap();
                StatusCode::SERVICE_UNAVAILABLE
            }),
        );
    let task = tokio::spawn(axum::serve(listener, routes).into_future());
    let mut client = timeout(LIMIT, WatchClient::connect_with(p.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(client.registry(), &hub.registry);
    assert!(matches!(
        next_ws(&mut client).await.kind,
        WatchEventKind::Snapshot { .. }
    ));
    assert!(p.spawns.lock().unwrap().is_empty());
    task.abort();
    hub.shutdown().await.unwrap();
}

#[tokio::test]
async fn incompatible_daemon_is_left_running() {
    let (_dir, p) = fixture();
    let hub = Hub::start(p.clone(), HubConfig::default()).await.unwrap();
    let mut file = hub.registry.clone();
    file.protocol_version += 1;
    atomic_write(&p.hub_registry_path(), &serde_json::to_vec(&file).unwrap()).unwrap();
    assert_eq!(
        WatchClient::ensure_daemon(p.as_ref())
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert!(p.spawns.lock().unwrap().is_empty());
    hub.shutdown().await.unwrap();
}

#[derive(Default)]
struct Repair(AtomicUsize);
impl DriftRepairHook for Repair {
    fn repair_if_needed(&self) -> io::Result<bool> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}
#[test]
fn breaker_counts_only_repairs_inside_window() {
    let hook = Repair::default();
    let mut guard = DriftController::default();
    for t in [0, 30000, 60000] {
        assert!(guard.poll(t, &hook).unwrap());
    }
    assert!(!guard.is_tripped());
    assert!(guard.poll(60001, &hook).unwrap());
    assert!(guard.is_tripped());
    assert!(!guard.poll(60002, &hook).unwrap());
    assert_eq!(hook.0.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn background_repair_reconciliation_and_keep_alive() {
    let (_dir, mut p) = fixture();
    Arc::get_mut(&mut p)
        .unwrap()
        .liveness
        .insert(44, ProcessLiveness::Exited);
    let repair = Arc::new(Repair::default());
    let hub = Hub::start(
        p.clone(),
        HubConfig {
            keep_alive: true,
            idle_shutdown_ms: 5,
            repair_interval_ms: 10,
            repair_hooks: vec![repair.clone()],
            reconcile_interval_ms: 40,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    sleep(Duration::from_millis(180)).await;
    assert_eq!(repair.0.load(Ordering::SeqCst), 3);
    let mut ws = WatchClient::connect_with(p).await.unwrap();
    next_ws(&mut ws).await;
    ingest(hub.registry.port).await;
    assert!(matches!(
        next_ws(&mut ws).await.kind,
        WatchEventKind::NodeUpdated { .. }
    ));
    assert!(matches!(
        next_ws(&mut ws).await.kind,
        WatchEventKind::NodeRemoved {
            reason: RemovalReason::ProcessExited,
            ..
        }
    ));
    hub.shutdown().await.unwrap();
}
