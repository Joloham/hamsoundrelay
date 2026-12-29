//! HTTP + WebSocket server: embedded phone page, PCM fan-out, debug endpoints.

use crate::shared::{RunState, Shared, FRAME_MS, MAX_LISTENERS, SAMPLE_RATE};
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::serve::ListenerExt;
use axum::Router;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_JS: &str = include_str!("../web/app.js");
const WORKLET_JS: &str = include_str!("../web/worklet.js");
const STYLE_CSS: &str = include_str!("../web/style.css");
const FAVICON_SVG: &str =
    include_str!("../flatpak/icons/io.github.joloham.HamSoundRelay.svg");

/// Phone status messages are tiny JSON text; keep the inbound WebSocket budget
/// far below tungstenite's 64 MiB / 16 MiB defaults. Outgoing audio frames are
/// ~1.9 KiB and unaffected by these read-side limits.
const MAX_WS_MESSAGE_BYTES: usize = 4 * 1024;
const MAX_WS_FRAME_BYTES: usize = 1024;
const MAX_REPORTED_BUFFER_MS: u32 = 10_000;
const MAX_REPORTED_UNDERRUNS: u32 = 1_000_000;
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self' ws: wss:; worker-src 'self'; media-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=(), usb=()";

#[derive(Deserialize)]
struct ClientStatus {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "bufferMs", default)]
    buffer_ms: u64,
    #[serde(default)]
    underruns: u64,
}

fn parse_status_update(txt: &str) -> Option<(u32, u32)> {
    let msg: ClientStatus = serde_json::from_str(txt).ok()?;
    if msg.kind != "status" {
        return None;
    }
    let buffer_ms = msg.buffer_ms.min(MAX_REPORTED_BUFFER_MS as u64) as u32;
    let underruns = msg.underruns.min(MAX_REPORTED_UNDERRUNS as u64) as u32;
    Some((buffer_ms, underruns))
}

/// Per-server shutdown signal; closing it explicitly ends WebSocket and `/pcm` streams.
#[derive(Clone)]
pub struct ServerControl {
    close_tx: watch::Sender<bool>,
}

impl ServerControl {
    pub fn new() -> Self {
        let (close_tx, _) = watch::channel(false);
        Self { close_tx }
    }

    pub fn close(&self) {
        let _ = self.close_tx.send(true);
    }

    fn subscribe(&self) -> watch::Receiver<bool> {
        self.close_tx.subscribe()
    }
}

#[derive(Clone)]
struct AppState {
    shared: Arc<Shared>,
    close_rx: watch::Receiver<bool>,
}

pub async fn serve(
    listener: TcpListener,
    shared: Arc<Shared>,
    control: ServerControl,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) {
    // Audio travels in many small, latency-sensitive WebSocket writes. Disable
    // Nagle so a pending ACK cannot hold the next frame back.
    let listener = listener.tap_io(|stream| {
        if let Err(e) = stream.set_nodelay(true) {
            tracing::warn!("could not set TCP_NODELAY on accepted socket: {e}");
        }
    });
    let debug_http = matches!(std::env::var("HAM_SOUND_RELAY_DEBUG_HTTP").as_deref(), Ok("1"));
    let app = router(shared, debug_http, control.subscribe());
    let service = app.into_make_service_with_connect_info::<SocketAddr>();
    if let Err(e) = axum::serve(listener, service).with_graceful_shutdown(shutdown).await {
        tracing::error!("http server error: {e}");
    }
}

fn router(shared: Arc<Shared>, debug_http: bool, close_rx: watch::Receiver<bool>) -> Router {
    let mut app = Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/worklet.js", get(worklet_js))
        .route("/style.css", get(style_css))
        .route("/favicon.svg", get(favicon_svg))
        .route("/ws", get(ws_handler));
    if debug_http {
        app = app
            .route("/pcm", get(pcm_handler))
            .route("/api/status", get(status_handler));
    }
    let state = AppState { shared, close_rx };
    app.layer(middleware::from_fn(guard_request))
        .with_state(state)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Authority {
    /// Canonical host: an IP literal (IPv6 without brackets) or `localhost`.
    host: String,
    port: u16,
}

fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = s.parse::<u16>().ok()?;
    (port != 0).then_some(port)
}

fn normalize_host(host: &str) -> Option<String> {
    if host.eq_ignore_ascii_case("localhost") {
        return Some("localhost".into());
    }
    host.parse::<Ipv4Addr>().ok().map(|ip| ip.to_string())
}

/// Parse an authority (`host[:port]` or `[ipv6][:port]`). Only IP literals and
/// `localhost` are accepted; anything else could be a DNS-rebinding hostname.
fn parse_authority(raw: &str, default_port: u16) -> Option<Authority> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'@' | b'/' | b'?' | b'#' | b',' | b'\\'))
    {
        return None;
    }
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        let ip = inside.parse::<Ipv6Addr>().ok()?;
        let port = if after.is_empty() {
            default_port
        } else {
            parse_port(after.strip_prefix(':')?)?
        };
        (ip.to_string(), port)
    } else {
        let mut parts = raw.split(':');
        let host = normalize_host(parts.next()?)?;
        let port = match (parts.next(), parts.next()) {
            (None, _) => default_port,
            (Some(p), None) => parse_port(p)?,
            _ => return None,
        };
        (host, port)
    };
    Some(Authority { host, port })
}

fn parse_host_header(headers: &HeaderMap) -> Option<Authority> {
    let mut values = headers.get_all(header::HOST).iter();
    let raw = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    parse_authority(raw, 80)
}

fn parse_origin(raw: &str) -> Option<Authority> {
    let (scheme, rest) = raw.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("http") {
        80
    } else if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        return None;
    };
    parse_authority(rest, default_port)
}

/// Missing `Origin` is allowed for non-browser clients; when present it must
/// match the request's `Host` (host and port), otherwise a cross-origin page
/// could open the WebSocket and listen to PC audio.
fn origin_allowed(headers: &HeaderMap, host: &Authority) -> bool {
    let mut values = headers.get_all(header::ORIGIN).iter();
    match values.next() {
        None => true,
        Some(value) => {
            if values.next().is_some() {
                return false;
            }
            let Ok(raw) = value.to_str() else {
                return false;
            };
            parse_origin(raw).is_some_and(|origin| origin == *host)
        }
    }
}

fn apply_security_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static(PERMISSIONS_POLICY),
    );
}

async fn guard_request(req: Request, next: Next) -> Response {
    let mut resp = if let Some(host) = parse_host_header(req.headers()) {
        if req.uri().path() == "/ws" && !origin_allowed(req.headers(), &host) {
            (StatusCode::FORBIDDEN, "origin not allowed").into_response()
        } else {
            next.run(req).await
        }
    } else {
        (StatusCode::BAD_REQUEST, "invalid Host header").into_response()
    };
    // Added after the handler so error/rejection responses carry them too.
    apply_security_headers(resp.headers_mut());
    resp
}

const VERSION_PLACEHOLDER: &str = "{{VERSION}}";

fn render_index() -> String {
    INDEX_HTML.replace(VERSION_PLACEHOLDER, env!("CARGO_PKG_VERSION"))
}

async fn index() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Html(render_index()))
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

async fn status_handler(State(app): State<AppState>) -> impl IntoResponse {
    let s = app.shared.snapshot();
    (
        [(header::CACHE_CONTROL, "no-store")],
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
        })),
    )
}

/// Debug endpoint: raw PCM, no framing. `curl -s http://IP:8765/pcm | ffplay -f s16le -ar 48000 -ch_layout mono -`
async fn pcm_handler(State(app): State<AppState>) -> Response {
    let rx = app.shared.audio_tx.subscribe();
    let channels = app.shared.channels().pcm_channels();
    let close_rx = app.close_rx;
    let stream = futures_util::stream::unfold((rx, close_rx), |(mut rx, mut close_rx)| async move {
        loop {
            if *close_rx.borrow() {
                return None;
            }
            tokio::select! {
                changed = close_rx.changed() => {
                    if changed.is_err() || *close_rx.borrow() {
                        return None;
                    }
                }
                r = rx.recv() => match r {
                    Ok(chunk) => {
                        return Some((Ok::<Bytes, std::io::Error>(chunk.pcm.clone()), (rx, close_rx)));
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return None,
                }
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
    State(app): State<AppState>,
) -> Response {
    if app.shared.listener_count() >= MAX_LISTENERS {
        return (StatusCode::SERVICE_UNAVAILABLE, "too many listeners").into_response();
    }
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let label = describe_client(ua);
    let ip = addr.ip().to_string();
    let shared = app.shared;
    let close_rx = app.close_rx;
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, shared, close_rx, label, ip))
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

struct ListenerGuard {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        self.shared.remove_listener(self.id);
    }
}

async fn handle_socket(
    socket: WebSocket,
    shared: Arc<Shared>,
    mut close_rx: watch::Receiver<bool>,
    label: String,
    ip: String,
) {
    let (mut sender, mut receiver) = socket.split();
    let Some(id) = shared.try_add_listener(label, ip) else {
        let _ = sender
            .send(Message::Close(Some(CloseFrame {
                code: 1013,
                reason: "too many listeners".into(),
            })))
            .await;
        return;
    };
    // Removes the listener on every exit path, including cancellation/panics.
    let _guard = ListenerGuard { shared: shared.clone(), id };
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
        return;
    }

    let mut ping = tokio::time::interval(Duration::from_secs(15));
    ping.tick().await; // consume the immediate first tick
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        if *close_rx.borrow() {
            let _ = sender
                .send(Message::Close(Some(CloseFrame {
                    code: 1001,
                    reason: "server restarting".into(),
                })))
                .await;
            break;
        }
        tokio::select! {
            changed = close_rx.changed() => {
                if changed.is_err() || *close_rx.borrow() {
                    let _ = sender
                        .send(Message::Close(Some(CloseFrame {
                            code: 1001,
                            reason: "server restarting".into(),
                        })))
                        .await;
                    break;
                }
            }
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
                    if let Some((buffer_ms, underruns)) = parse_status_update(&txt) {
                        shared.update_listener(id, buffer_ms, underruns);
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (name, value) in pairs {
            h.append(name.clone(), value.parse().unwrap());
        }
        h
    }

    #[test]
    fn host_header_accepts_ip_literals_and_localhost() {
        let ok = |v: &str| parse_authority(v, 80);
        assert_eq!(
            ok("192.168.1.20:8765"),
            Some(Authority { host: "192.168.1.20".into(), port: 8765 })
        );
        assert_eq!(
            ok("[::1]:8765"),
            Some(Authority { host: "::1".into(), port: 8765 })
        );
        assert_eq!(
            ok("[2001:db8::1]"),
            Some(Authority { host: "2001:db8::1".into(), port: 80 })
        );
        assert_eq!(
            ok("LOCALHOST:8765"),
            Some(Authority { host: "localhost".into(), port: 8765 })
        );
        assert_eq!(
            ok("127.0.0.1"),
            Some(Authority { host: "127.0.0.1".into(), port: 80 })
        );

        for bad in [
            "",
            "evil.example",
            "evil.example:8765",
            "localhost.evil.example",
            "192.168.1.20:0",
            "192.168.1.20:99999",
            "192.168.1.20:abc",
            "user@192.168.1.20",
            "192.168.1.20/path",
            "[::1",
            "[not-v6]:8765",
            "::1",
            "192.168.1.20:1:2",
        ] {
            assert_eq!(ok(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn host_header_requires_exactly_one_valid_value() {
        let single = headers(&[(header::HOST, "127.0.0.1:8765")]);
        assert_eq!(
            parse_host_header(&single),
            Some(Authority { host: "127.0.0.1".into(), port: 8765 })
        );

        let missing = HeaderMap::new();
        assert_eq!(parse_host_header(&missing), None);

        let duplicate =
            headers(&[(header::HOST, "127.0.0.1:8765"), (header::HOST, "127.0.0.1:8765")]);
        assert_eq!(parse_host_header(&duplicate), None);
    }

    #[test]
    fn origin_matches_host_authority() {
        let host = parse_authority("192.168.1.20:8765", 80).unwrap();
        assert!(origin_allowed(&HeaderMap::new(), &host));
        assert!(origin_allowed(
            &headers(&[(header::ORIGIN, "http://192.168.1.20:8765")]),
            &host
        ));
        assert!(origin_allowed(
            &headers(&[(header::ORIGIN, "HTTP://192.168.1.20:8765")]),
            &host
        ));
        assert!(!origin_allowed(
            &headers(&[(header::ORIGIN, "http://192.168.1.20:9999")]),
            &host
        ));
        assert!(!origin_allowed(
            &headers(&[(header::ORIGIN, "http://192.168.1.99:8765")]),
            &host
        ));
        assert!(!origin_allowed(
            &headers(&[(header::ORIGIN, "http://evil.example:8765")]),
            &host
        ));
        assert!(!origin_allowed(
            &headers(&[(header::ORIGIN, "null")]),
            &host
        ));
        assert!(!origin_allowed(
            &headers(&[(header::ORIGIN, "http://192.168.1.20:8765/path")]),
            &host
        ));

        let duplicate = headers(&[
            (header::ORIGIN, "http://192.168.1.20:8765"),
            (header::ORIGIN, "http://192.168.1.20:8765"),
        ]);
        assert!(!origin_allowed(&duplicate, &host));
    }

    #[test]
    fn origin_ipv6_and_default_ports_match() {
        let host = parse_authority("[::1]:8765", 80).unwrap();
        assert!(origin_allowed(
            &headers(&[(header::ORIGIN, "http://[0:0:0:0:0:0:0:1]:8765")]),
            &host
        ));

        let host80 = parse_authority("localhost", 80).unwrap();
        assert!(origin_allowed(
            &headers(&[(header::ORIGIN, "http://localhost")]),
            &host80
        ));
        assert!(!origin_allowed(
            &headers(&[(header::ORIGIN, "https://localhost")]),
            &host80
        ));
    }

    #[test]
    fn security_headers_are_applied() {
        let mut h = HeaderMap::new();
        apply_security_headers(&mut h);
        assert_eq!(
            h.get(header::CONTENT_SECURITY_POLICY).unwrap().to_str().unwrap(),
            CONTENT_SECURITY_POLICY
        );
        assert_eq!(h.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(h.get(header::REFERRER_POLICY).unwrap(), "no-referrer");
        assert_eq!(h.get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
        assert_eq!(
            h.get("permissions-policy").unwrap().to_str().unwrap(),
            PERMISSIONS_POLICY
        );
    }

    #[test]
    fn status_updates_are_bounded() {
        assert_eq!(
            parse_status_update(r#"{"type":"status","bufferMs":73,"underruns":2}"#),
            Some((73, 2))
        );
        assert_eq!(
            parse_status_update(r#"{"type":"status","bufferMs":4294967295,"underruns":4294967295}"#),
            Some((MAX_REPORTED_BUFFER_MS, MAX_REPORTED_UNDERRUNS))
        );
        assert_eq!(parse_status_update(r#"{"type":"status","bufferMs":-1}"#), None);
        assert_eq!(parse_status_update(r#"{"type":"status","underruns":"x"}"#), None);
        assert_eq!(parse_status_update(r#"{"type":"status"}"#), Some((0, 0)));
        assert_eq!(parse_status_update(r#"{"type":"hello","bufferMs":10}"#), None);
        assert_eq!(parse_status_update("not json"), None);
    }

    #[test]
    fn phone_page_embeds_current_version_without_placeholder() {
        let html = render_index();
        assert!(
            html.contains(&format!("Ham Sound Relay v{}", env!("CARGO_PKG_VERSION"))),
            "rendered page should contain the package version"
        );
        assert!(!html.contains(VERSION_PLACEHOLDER), "placeholder was not replaced");
    }

    #[tokio::test]
    async fn pcm_stream_closes_when_server_stops() {
        let shared = Shared::new(&crate::config::Settings::default());
        let control = ServerControl::new();
        let app = AppState { shared, close_rx: control.subscribe() };
        let resp = pcm_handler(State(app)).await;
        let mut body = Box::pin(resp.into_body().into_data_stream());
        control.close();
        let next = tokio::time::timeout(Duration::from_secs(1), body.next()).await.unwrap();
        assert!(next.is_none(), "pcm stream should end after close, got {next:?}");
    }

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
