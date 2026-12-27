//! HTTP + WebSocket server: embedded phone page, PCM fan-out, debug endpoints.

use crate::shared::{RunState, Shared, FRAME_MS, SAMPLE_RATE};
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const WORKLET_JS: &str = include_str!("../web/worklet.js");
const STYLE_CSS: &str = include_str!("../web/style.css");
const FAVICON_SVG: &str =
    include_str!("../flatpak/icons/io.github.joloham.HamSoundRelay.svg");

pub async fn serve(
    listener: TcpListener,
    shared: Arc<Shared>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) {
    let app = router(shared);
    let service = app.into_make_service_with_connect_info::<SocketAddr>();
    if let Err(e) = axum::serve(listener, service).with_graceful_shutdown(shutdown).await {
        tracing::error!("http server error: {e}");
    }
}

fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/worklet.js", get(worklet_js))
        .route("/style.css", get(style_css))
        .route("/favicon.svg", get(favicon_svg))
        .route("/ws", get(ws_handler))
        .route("/pcm", get(pcm_handler))
        .route("/api/status", get(status_handler))
        .with_state(shared)
}

async fn index() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Html(INDEX_HTML))
}

async fn app_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], APP_JS)
}

async fn worklet_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], WORKLET_JS)
}

async fn style_css() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], STYLE_CSS)
}

async fn favicon_svg() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        FAVICON_SVG,
    )
}

async fn status_handler(State(shared): State<Arc<Shared>>) -> impl IntoResponse {
    let s = shared.snapshot();
    axum::Json(serde_json::json!({
        "state": match &s.state {
            RunState::Error(_) => "error",
            RunState::Idle => "idle",
            RunState::Starting => "starting",
            RunState::Streaming => "streaming",
            RunState::Stopping => "stopping",
        },
        "streaming": s.state == RunState::Streaming,
        "channels": s.channels.as_str(),
        "mode": s.mode.as_str(),
        "port": s.port,
        "url": s.url,
        "previousSink": s.previous_sink,
        "chunkRate": s.chunk_rate,
        "listeners": s.listeners,
        "lastError": s.last_error,
    }))
}

/// Debug endpoint: raw PCM, no framing. `curl -s http://IP:8765/pcm | ffplay -f s16le -ar 48000 -ch_layout mono -`
async fn pcm_handler(State(shared): State<Arc<Shared>>) -> Response {
    let rx = shared.audio_tx.subscribe();
    let channels = shared.channels().pcm_channels();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(chunk) => {
                    return Some((Ok::<Bytes, std::io::Error>(chunk.pcm.clone()), rx));
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    });
    let mut resp = Body::from_stream(stream).into_response();
    let ct = format!("audio/L16;rate={SAMPLE_RATE};channels={channels}");
    if let Ok(v) = ct.parse() {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    resp.headers_mut().insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    resp
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(shared): State<Arc<Shared>>,
) -> Response {
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let label = describe_client(ua);
    let ip = addr.ip().to_string();
    ws.on_upgrade(move |socket| handle_socket(socket, shared, label, ip))
}

/// "Android · Chrome", "iPhone · Safari", ... from a User-Agent string.
pub fn describe_client(ua: &str) -> String {
    let os = if ua.contains("Android") {
        "Android"
    } else if ua.contains("iPhone") {
        "iPhone"
    } else if ua.contains("iPad") {
        "iPad"
    } else if ua.contains("Macintosh") {
        "macOS"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    let browser = if ua.contains("Edg/") {
        "Edge"
    } else if ua.contains("Firefox/") {
        "Firefox"
    } else if ua.contains("Chrome/") && !ua.contains("Chromium") {
        "Chrome"
    } else if ua.contains("Chromium") {
        "Chromium"
    } else if ua.contains("Safari/") {
        "Safari"
    } else {
        ""
    };
    match (os, browser) {
        ("", "") => "Browser".to_string(),
        (o, "") => o.to_string(),
        ("", b) => b.to_string(),
        (o, b) => format!("{o} · {b}"),
    }
}

async fn handle_socket(socket: WebSocket, shared: Arc<Shared>, label: String, ip: String) {
    let (mut sender, mut receiver) = socket.split();
    let id = shared.add_listener(label, ip);
    let mut audio_rx = shared.audio_tx.subscribe();
    let mut ctrl_rx = shared.ctrl_tx.subscribe();

    let hello = {
        let snap = shared.snapshot();
        serde_json::json!({
            "type": "hello",
            "version": 1,
            "sampleRate": SAMPLE_RATE,
            "frameMs": FRAME_MS,
            "channels": snap.channels.as_str(),
            "streaming": snap.state == RunState::Streaming,
        })
        .to_string()
    };
    if sender.send(Message::Text(hello.into())).await.is_err() {
        shared.remove_listener(id);
        return;
    }

    let mut ping = tokio::time::interval(Duration::from_secs(15));
    ping.tick().await; // consume the immediate first tick
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            r = audio_rx.recv() => match r {
                Ok(chunk) => {
                    let mut frame = Vec::with_capacity(8 + chunk.pcm.len());
                    frame.extend_from_slice(&chunk.sample_index.to_le_bytes());
                    frame.extend_from_slice(&chunk.pcm);
                    if sender.send(Message::Binary(frame.into())).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            r = ctrl_rx.recv() => match r {
                Ok(txt) => {
                    if sender.send(Message::Text(txt.into())).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => {}
            },
            m = receiver.next() => match m {
                Some(Ok(Message::Text(txt))) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        if v.get("type").and_then(|t| t.as_str()) == Some("status") {
                            let buffer_ms = v.get("bufferMs").and_then(|x| x.as_u64()).unwrap_or(0).min(u32::MAX as u64) as u32;
                            let underruns = v.get("underruns").and_then(|x| x.as_u64()).unwrap_or(0).min(u32::MAX as u64) as u32;
                            shared.update_listener(id, buffer_ms, underruns);
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            },
            _ = ping.tick() => {
                if sender.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
        }
    }
    shared.remove_listener(id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_labels() {
        assert_eq!(
            describe_client("Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Mobile Safari/537.36"),
            "Android · Chrome"
        );
        assert_eq!(
            describe_client("Mozilla/5.0 (iPhone; CPU iPhone OS 19_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/19.0 Mobile/15E148 Safari/604.1"),
            "iPhone · Safari"
        );
        assert_eq!(describe_client("curl/8.0"), "Browser");
        assert_eq!(describe_client("Mozilla/5.0 (X11; Linux x86_64) Gecko/20100101 Firefox/140.0"), "Linux · Firefox");
    }
}
