use super::*;
use axum::{
    Json, Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, StatusCode, header::ACCESS_CONTROL_ALLOW_ORIGIN},
    response::{
        IntoResponse, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use futures_util::stream;
use std::convert::Infallible;

type App = Arc<Shared>;

pub fn router(shared: App) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/v1/snapshot", get(snapshot))
        .route("/v1/stream", get(sse))
        .route_layer(axum::middleware::map_response(
            |mut res: axum::response::Response| async move {
                res.headers_mut()
                    .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
                res
            },
        ))
        .route("/v1/events", post(ingest))
        .route("/v1/ws", get(ws))
        .with_state(shared)
}

async fn health(State(app): State<App>) -> Json<HealthResponse> {
    let node_count = app.engine.lock().unwrap().node_count();
    let subscriber_count = app.audience.lock().unwrap().count;
    Json(HealthResponse {
        protocol_version: PROTOCOL_VERSION,
        binary_version: app.registry.binary_version.clone(),
        instance_id: app.registry.instance_id.clone(),
        uptime_ms: app.started.elapsed().as_millis() as u64,
        node_count,
        subscriber_count,
    })
}

async fn ingest(State(app): State<App>, Json(signal): Json<NormalizedSignal>) -> StatusCode {
    if signal.schema_version != SCHEMA_VERSION || signal.session_id.trim().is_empty() {
        return StatusCode::UNPROCESSABLE_ENTITY;
    }
    app.update(|engine| engine.apply(signal, now_ms()));
    StatusCode::ACCEPTED
}

async fn snapshot(State(app): State<App>) -> Json<WatchEvent> {
    Json(app.engine.lock().unwrap().snapshot(now_ms()))
}

struct Subscription {
    app: App,
    first: Option<Arc<WatchEvent>>,
    events: broadcast::Receiver<Arc<WatchEvent>>,
    stop: watch::Receiver<bool>,
}

impl Subscription {
    fn new(app: App) -> Result<Self, StatusCode> {
        let stop = app.stopping.subscribe();
        {
            let mut audience = app.audience.lock().unwrap();
            if *stop.borrow() {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            audience.count += 1;
        }
        // All publication and subscription boundaries are serialized by the engine lock.
        let (first, events) = {
            let engine = app.engine.lock().unwrap();
            (
                Some(Arc::new(engine.snapshot(now_ms()))),
                app.events.subscribe(),
            )
        };
        Ok(Self {
            app,
            first,
            events,
            stop,
        })
    }

    async fn next(&mut self) -> Option<Arc<WatchEvent>> {
        if let Some(event) = self.first.take() {
            return Some(event);
        }
        tokio::select! {
            biased;
            _ = self.stop.wait_for(|v| *v) => None,
            result = self.events.recv() => match result {
                Ok(event) => Some(event),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let engine = self.app.engine.lock().unwrap();
                    self.events = self.app.events.subscribe();
                    Some(Arc::new(engine.snapshot(now_ms())))
                }
                Err(_) => None,
            },
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut audience = self.app.audience.lock().unwrap();
        audience.count -= 1;
        if audience.count == 0 {
            audience.empty_since = Some(Instant::now());
        }
    }
}

async fn sse(State(app): State<App>) -> Result<impl IntoResponse, StatusCode> {
    let stream = stream::unfold(Subscription::new(app)?, |mut sub| async move {
        let event = sub.next().await?;
        let item = Event::default().json_data(event.as_ref()).ok()?;
        Some((Ok::<_, Infallible>(item), sub))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

async fn ws(
    State(app): State<App>,
    upgrade: WebSocketUpgrade,
) -> Result<impl IntoResponse, StatusCode> {
    let sub = Subscription::new(app)?;
    Ok(upgrade.on_upgrade(move |socket| stream_ws(socket, sub)))
}

async fn stream_ws(mut socket: WebSocket, mut sub: Subscription) {
    let mut stop = sub.stop.clone();
    loop {
        let event = tokio::select! {
            frame = socket.recv() => match frame {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => continue,
            },
            event = sub.next() => match event { Some(event)=>event,None=>break },
        };
        let Ok(data) = serde_json::to_string(event.as_ref()) else {
            break;
        };
        tokio::select! {
            _ = stop.wait_for(|v| *v) => break,
            result = socket.send(Message::Text(data.into())) => if result.is_err() {break},
        }
    }
}
