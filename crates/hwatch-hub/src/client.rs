use super::*;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Empty, Limited};
use hwatch_platform::{NativePlatform, SpawnResult};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_tungstenite::{WebSocketStream, connect_async, tungstenite::Message};

type Socket = WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// A subscription owns no daemon lifetime. Dropping it closes only its socket.
pub struct WatchClient {
    platform: Arc<dyn HubPlatform>,
    socket: Option<Socket>,
    first: Option<WatchEvent>,
    registry: HubRegistry,
    detached_from_job: Option<bool>,
}

impl WatchClient {
    pub async fn connect() -> io::Result<Self> {
        Self::connect_with(Arc::new(NativePlatform::new().map_err(io::Error::other)?)).await
    }

    pub async fn connect_with(platform: Arc<dyn HubPlatform>) -> io::Result<Self> {
        let mut spawned = None;
        let mut retries = [50, 100].into_iter();
        loop {
            // A daemon can retire after the health probe and before WS registration.
            let attempt = async {
                let registry = Self::resolve(platform.as_ref(), &mut spawned).await?;
                let (socket, snapshot) =
                    time::timeout(Duration::from_secs(3), subscribe(registry.port)).await??;
                Ok::<_, io::Error>((registry, socket, snapshot))
            }
            .await;
            match attempt {
                Ok((registry, socket, snapshot)) => {
                    // Another application may have won the singleton race.
                    let detached_from_job = spawned
                        .filter(|s| s.pid == registry.pid)
                        .map(|s| s.detached_from_job);
                    return Ok(Self {
                        platform,
                        socket: Some(socket),
                        first: Some(snapshot),
                        registry,
                        detached_from_job,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::Unsupported => return Err(err),
                Err(err) => {
                    let Some(ms) = retries.next() else {
                        return Err(err);
                    };
                    time::sleep(Duration::from_millis(ms)).await;
                }
            }
        }
    }

    pub fn registry(&self) -> &HubRegistry {
        &self.registry
    }

    /// None if another client started the Hub. False means a parent Job can terminate it.
    pub fn hub_detached_from_job(&self) -> Option<bool> {
        self.detached_from_job
    }

    /// Reuse an active compatible daemon or launch the installed shared binary once.
    pub async fn ensure_daemon(platform: &dyn HubPlatform) -> io::Result<HubRegistry> {
        Self::resolve(platform, &mut None).await
    }

    async fn resolve(
        platform: &dyn HubPlatform,
        spawned: &mut Option<SpawnResult>,
    ) -> io::Result<HubRegistry> {
        let path = platform.hub_registry_path();
        if let Some(registry) = discover(&path).await? {
            return Ok(registry);
        }
        let executable = platform
            .shared_bin_dir()
            .join(format!("hwatch{}", std::env::consts::EXE_SUFFIX));
        *spawned = Some(
            platform
                .spawn_detached(&executable, &["daemon"])
                .map_err(io::Error::other)?,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            time::sleep(Duration::from_millis(50)).await;
            if let Some(registry) = discover(&path).await? {
                return Ok(registry);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "daemon did not become ready",
        ))
    }

    /// A fresh snapshot always starts a new connection, including after a restart.
    pub async fn next_event(&mut self) -> io::Result<WatchEvent> {
        if let Some(event) = self.first.take() {
            return Ok(event);
        }
        let mut delay = Duration::from_millis(100);
        loop {
            if let Some(socket) = &mut self.socket {
                if let Ok(event) = receive(socket).await {
                    return Ok(event);
                }
                self.socket = None;
            }
            time::sleep(delay).await;
            match Self::connect_with(self.platform.clone()).await {
                Ok(mut client) => {
                    if client.registry.instance_id == self.registry.instance_id {
                        client.detached_from_job = self.detached_from_job;
                    }
                    *self = client;
                    return Ok(self
                        .first
                        .take()
                        .expect("connect validates the initial snapshot"));
                }
                Err(err) if err.kind() == io::ErrorKind::Unsupported => return Err(err),
                Err(_) => delay = (delay * 2).min(Duration::from_secs(5)),
            }
        }
    }
}

async fn discover(path: &std::path::Path) -> io::Result<Option<HubRegistry>> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let Ok(registry) = serde_json::from_slice::<HubRegistry>(&bytes) else {
        return Ok(None);
    };
    if registry.host != "127.0.0.1" || registry.port == 0 {
        return Ok(None);
    }
    let Ok(Ok(health)) = time::timeout(PROBE_TIMEOUT, health(registry.port)).await else {
        return Ok(None);
    };
    if health.protocol_version != PROTOCOL_VERSION || registry.protocol_version != PROTOCOL_VERSION
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "incompatible hwatch protocol",
        ));
    }
    if health.instance_id != registry.instance_id {
        return Ok(None);
    }
    Ok(Some(registry))
}

async fn health(port: u16) -> io::Result<HealthResponse> {
    let socket = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    let (mut tx, conn) = http1::handshake(TokioIo::new(socket))
        .await
        .map_err(io::Error::other)?;
    tokio::spawn(conn);
    let request = Request::get("/healthz")
        .header("Host", format!("127.0.0.1:{port}"))
        .header("Connection", "close")
        .body(Empty::<Bytes>::new())
        .map_err(io::Error::other)?;
    let response = tx.send_request(request).await.map_err(io::Error::other)?;
    if !response.status().is_success() {
        return Err(io::ErrorKind::NotConnected.into());
    }
    let bytes = Limited::new(response.into_body(), 16 * 1024)
        .collect()
        .await
        .map_err(io::Error::other)?
        .to_bytes();
    Ok(serde_json::from_slice(&bytes)?)
}

async fn subscribe(port: u16) -> io::Result<(Socket, WatchEvent)> {
    let (mut socket, _) = connect_async(format!("ws://127.0.0.1:{port}/v1/ws"))
        .await
        .map_err(io::Error::other)?;
    let first = receive(&mut socket).await?;
    if !matches!(first.kind, WatchEventKind::Snapshot { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing initial snapshot",
        ));
    }
    Ok((socket, first))
}

async fn receive(socket: &mut Socket) -> io::Result<WatchEvent> {
    while let Some(frame) = socket.next().await {
        match frame.map_err(io::Error::other)? {
            Message::Text(data) => return Ok(serde_json::from_str(&data)?),
            Message::Close(_) => break,
            _ => continue,
        }
    }
    Err(io::ErrorKind::UnexpectedEof.into())
}
