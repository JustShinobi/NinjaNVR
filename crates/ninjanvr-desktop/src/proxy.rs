use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::extract::ws::{
    CloseFrame as AxumCloseFrame, Message as AxumWsMsg, WebSocket, WebSocketUpgrade,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio_tungstenite::tungstenite::Error as TungError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{
    CloseFrame as TungCloseFrame, Message as TungWsMsg,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};

use crate::gateway::GatewayState;

const UPSTREAM_SANDBOX_CSP: &str = "sandbox; default-src 'none'; img-src 'self' data: blob:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; frame-ancestors 'self'";
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn is_hop_by_hop(name: &HeaderName) -> bool {
    let s = name.as_str();
    HOP_BY_HOP_HEADERS.iter().any(|h| s.eq_ignore_ascii_case(h))
}

struct UpstreamSnapshot {
    profile_id: String,
    server_url: String,
    http_client: reqwest::Client,
    tls_config: Arc<rustls::ClientConfig>,
    api_token: Option<String>,
    cookie_header: Option<String>,
}

async fn snapshot_active_upstream(
    state: &GatewayState,
) -> Option<(UpstreamSnapshot, tokio::sync::watch::Receiver<u64>, u64)> {
    let guard = state.inner.read().await;
    let pool = guard.active_pool.as_ref()?;
    let api_token = guard
        .vault
        .get(&pool.profile_id)
        .and_then(|e| e.api_token.clone());
    let cookie_header = guard.vault.cookie_header_value(&pool.profile_id);
    let mut epoch_rx = state.epoch_tx.subscribe();
    let initial_epoch = *epoch_rx.borrow_and_update();
    Some((
        UpstreamSnapshot {
            profile_id: pool.profile_id.clone(),
            server_url: pool.server_url.clone(),
            http_client: pool.http_client.clone(),
            tls_config: pool.tls_config.clone(),
            api_token,
            cookie_header,
        },
        epoch_rx,
        initial_epoch,
    ))
}

pub async fn proxy_http_handler(State(state): State<GatewayState>, req: Request<Body>) -> Response {
    let Some((upstream, _epoch_rx, _initial_epoch)) = snapshot_active_upstream(&state).await else {
        if req.uri().path() == "/api/auth/providers" {
            return axum::Json(json!({
                "enabled": false,
                "authenticated": false,
                "desktop_unconfigured": true
            }))
            .into_response();
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "message": "No active NinjaNVR server profile configured" })),
        )
            .into_response();
    };

    let path_and_query = req
        .uri()
        .path_and_query()
        .map_or_else(|| req.uri().path(), |pq| pq.as_str());
    let target_url = format!("{}{path_and_query}", upstream.server_url);

    let (parts, body) = req.into_parts();
    let Ok(method) = reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) else {
        return (StatusCode::BAD_REQUEST, "Invalid HTTP method").into_response();
    };

    let mut builder = upstream.http_client.request(method, &target_url);
    for (name, val) in &parts.headers {
        if is_hop_by_hop(name)
            || *name == header::HOST
            || *name == header::COOKIE
            || *name == header::AUTHORIZATION
            || *name == header::ORIGIN
            || *name == header::REFERER
        {
            continue;
        }
        builder = builder.header(name.as_str(), val.as_bytes());
    }

    if let Ok(origin_hdr) = HeaderValue::from_str(&upstream.server_url) {
        builder = builder.header(header::ORIGIN.as_str(), origin_hdr.as_bytes());
    }
    if let Some(token) = &upstream.api_token {
        builder = builder.bearer_auth(token);
    }
    if let Some(cookie_str) = &upstream.cookie_header {
        builder = builder.header(header::COOKIE.as_str(), cookie_str.as_bytes());
    }

    let req_body = reqwest::Body::wrap_stream(body.into_data_stream());
    let upstream_resp = match builder.body(req_body).send().await {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                axum::Json(json!({
                    "message": format!("Upstream NinjaNVR server unreachable: {err}")
                })),
            )
                .into_response();
        }
    };

    finalize_upstream_http_response(
        &state,
        &upstream,
        &parts.method,
        parts.uri.path(),
        upstream_resp,
    )
    .await
}

pub(crate) fn sanitize_upstream_location(raw_loc: &str, upstream_origin: &str) -> Option<String> {
    let trimmed = raw_loc.trim();
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return None;
    }
    if trimmed.starts_with('/') {
        if trimmed.starts_with("//") {
            return None;
        }
        return Some(trimmed.to_string());
    }
    let stripped = trimmed.strip_prefix(upstream_origin)?;
    if stripped.is_empty() {
        return Some("/".to_string());
    }
    if stripped.starts_with("//") {
        return None;
    }
    if stripped.starts_with('/') {
        return Some(stripped.to_string());
    }
    if stripped.starts_with('?') || stripped.starts_with('#') {
        return Some(format!("/{stripped}"));
    }
    None
}

async fn finalize_upstream_http_response(
    state: &GatewayState,
    upstream: &UpstreamSnapshot,
    req_method: &Method,
    req_path: &str,
    upstream_resp: reqwest::Response,
) -> Response {
    let status =
        StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);

    let mut captured_cookies = Vec::new();
    let mut out_headers = HeaderMap::new();
    for (name, val) in upstream_resp.headers() {
        let Ok(axum_name) = HeaderName::from_bytes(name.as_str().as_bytes()) else {
            continue;
        };
        if is_hop_by_hop(&axum_name)
            || axum_name == header::CONTENT_SECURITY_POLICY
            || axum_name == header::X_CONTENT_TYPE_OPTIONS
        {
            continue;
        }
        if axum_name == header::SET_COOKIE {
            if let Ok(raw_sc) = val.to_str() {
                captured_cookies.push(raw_sc.to_string());
            }
            continue;
        }
        if axum_name == header::LOCATION {
            if let Ok(loc) = val.to_str()
                && let Some(safe_rel) = sanitize_upstream_location(loc, &upstream.server_url)
                && let Ok(hv) = HeaderValue::from_str(&safe_rel)
            {
                out_headers.append(axum_name, hv);
            }
            continue;
        }
        if let Ok(hv) = HeaderValue::from_bytes(val.as_bytes()) {
            out_headers.append(axum_name, hv);
        }
    }

    out_headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(UPSTREAM_SANDBOX_CSP),
    );
    out_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );

    let is_post_logout =
        *req_method == Method::POST && (req_path == "/api/logout" || req_path == "/logout");
    let is_post_login_ok =
        *req_method == Method::POST && req_path == "/api/login" && status.is_success();
    let is_unauthorized_session = status == StatusCode::UNAUTHORIZED
        && upstream.cookie_header.is_some()
        && req_path != "/api/login";

    if !captured_cookies.is_empty() || is_post_logout || is_unauthorized_session {
        let mut guard = state.inner.write().await;
        let profile_still_matches = guard
            .config
            .profiles
            .iter()
            .any(|p| p.id == upstream.profile_id && p.url == upstream.server_url);
        if profile_still_matches {
            let mut changed = false;
            if is_post_logout || is_unauthorized_session {
                guard.vault.clear_cookies(&upstream.profile_id);
                state.epoch_tx.send_modify(|e| *e = e.wrapping_add(1));
                changed = true;
            }
            if is_post_login_ok && guard.vault.has_api_token(&upstream.profile_id) {
                guard.vault.set_api_token(&upstream.profile_id, None);
                changed = true;
            }
            for raw_sc in &captured_cookies {
                if guard
                    .vault
                    .apply_set_cookie_header(&upstream.profile_id, raw_sc)
                {
                    changed = true;
                }
            }
            if changed {
                let _ = guard.vault.save_atomic(&state.vault_path);
            }
        }
    }

    let stream = upstream_resp
        .bytes_stream()
        .map(|chunk| chunk.map_err(std::io::Error::other));
    (status, out_headers, Body::from_stream(stream)).into_response()
}

pub async fn proxy_ws_handler(
    State(state): State<GatewayState>,
    ws: WebSocketUpgrade,
    req: Request<Body>,
) -> Response {
    let Some((upstream, mut epoch_rx, initial_epoch)) = snapshot_active_upstream(&state).await
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({ "message": "No active NinjaNVR server profile configured" })),
        )
            .into_response();
    };

    let path_and_query = req.uri().path_and_query().map_or_else(
        || req.uri().path().to_string(),
        |pq| pq.as_str().to_string(),
    );
    let ws_base = if let Some(rest) = upstream.server_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = upstream.server_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return (StatusCode::BAD_REQUEST, "Unsupported upstream URL scheme").into_response();
    };
    let target_ws_url = format!("{ws_base}{path_and_query}");
    let requested_proto = req
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut ws_req = match target_ws_url.into_client_request() {
        Ok(r) => r,
        Err(_) => return (StatusCode::BAD_REQUEST, "Invalid WebSocket URL").into_response(),
    };
    if let Ok(origin_hv) = HeaderValue::from_str(&upstream.server_url) {
        ws_req.headers_mut().insert(header::ORIGIN, origin_hv);
    }
    if let Some(tok) = &upstream.api_token
        && let Ok(auth_hv) = HeaderValue::from_str(&format!("Bearer {tok}"))
    {
        ws_req.headers_mut().insert(header::AUTHORIZATION, auth_hv);
    }
    if let Some(cookie_str) = &upstream.cookie_header
        && let Ok(cookie_hv) = HeaderValue::from_str(cookie_str)
    {
        ws_req.headers_mut().insert(header::COOKIE, cookie_hv);
    }
    if let Some(proto) = &requested_proto
        && let Ok(proto_hv) = HeaderValue::from_str(proto)
    {
        ws_req
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, proto_hv);
    }

    let connector = Connector::Rustls(upstream.tls_config.clone());
    let dial_res = tokio::select! {
        changed = epoch_rx.changed() => {
            if changed.is_err() || *epoch_rx.borrow() != initial_epoch {
                return (StatusCode::CONFLICT, "Active server profile switched").into_response();
            }
            return (StatusCode::BAD_GATEWAY, "WebSocket dial interrupted").into_response();
        }
        timed = tokio::time::timeout(
            WS_CONNECT_TIMEOUT,
            connect_async_tls_with_config(ws_req, None, true, Some(connector)),
        ) => timed,
    };

    let (upstream_socket, handshake_resp) = match dial_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(TungError::Http(http_resp))) => {
            let code = StatusCode::from_u16(http_resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            return (code, "Upstream WebSocket handshake rejected").into_response();
        }
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("Upstream WebSocket unreachable: {err}"),
            )
                .into_response();
        }
        Err(_) => {
            return (StatusCode::GATEWAY_TIMEOUT, "Upstream WebSocket timed out").into_response();
        }
    };

    let accepted_proto = handshake_resp
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let upgrade = if let Some(proto) = accepted_proto {
        ws.protocols([proto])
    } else {
        ws
    };

    upgrade.on_upgrade(move |client_socket| async move {
        let _ = bridge_websocket_pair(client_socket, upstream_socket, &mut epoch_rx, initial_epoch)
            .await;
    })
}

async fn bridge_websocket_pair(
    client_socket: WebSocket,
    upstream_socket: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    epoch_rx: &mut tokio::sync::watch::Receiver<u64>,
    initial_epoch: u64,
) -> anyhow::Result<()> {
    let (mut client_sink, mut client_stream) = client_socket.split();
    let (mut upstream_sink, mut upstream_stream) = upstream_socket.split();
    let mut keepalive = tokio::time::interval(WS_KEEPALIVE_INTERVAL);
    keepalive.tick().await;

    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                if upstream_sink.send(TungWsMsg::Ping(bytes::Bytes::new())).await.is_err() {
                    let _ = client_sink.close().await;
                    break;
                }
            }
            changed = epoch_rx.changed() => {
                if changed.is_err() || *epoch_rx.borrow() != initial_epoch {
                    let _ = client_sink.close().await;
                    let _ = upstream_sink.close().await;
                    break;
                }
            }
            c_msg = client_stream.next() => {
                match c_msg {
                    Some(Ok(msg)) => {
                        if let Some(t_msg) = axum_to_tung_msg(msg)
                            && upstream_sink.send(t_msg).await.is_err()
                        {
                            break;
                        }
                    }
                    _ => {
                        let _ = upstream_sink.close().await;
                        break;
                    }
                }
            }
            u_msg = upstream_stream.next() => {
                match u_msg {
                    Some(Ok(msg)) => {
                        if let Some(a_msg) = tung_to_axum_msg(msg)
                            && client_sink.send(a_msg).await.is_err()
                        {
                            break;
                        }
                    }
                    _ => {
                        let _ = client_sink.close().await;
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

fn axum_to_tung_msg(msg: AxumWsMsg) -> Option<TungWsMsg> {
    match msg {
        AxumWsMsg::Text(t) => Some(TungWsMsg::Text(t.as_str().into())),
        AxumWsMsg::Binary(b) => Some(TungWsMsg::Binary(b)),
        AxumWsMsg::Ping(p) => Some(TungWsMsg::Ping(p)),
        AxumWsMsg::Pong(p) => Some(TungWsMsg::Pong(p)),
        AxumWsMsg::Close(cf) => Some(TungWsMsg::Close(cf.map(|f| TungCloseFrame {
            code: CloseCode::from(f.code),
            reason: f.reason.as_str().into(),
        }))),
    }
}

fn tung_to_axum_msg(msg: TungWsMsg) -> Option<AxumWsMsg> {
    match msg {
        TungWsMsg::Text(t) => Some(AxumWsMsg::Text(t.as_str().into())),
        TungWsMsg::Binary(b) => Some(AxumWsMsg::Binary(b)),
        TungWsMsg::Ping(p) => Some(AxumWsMsg::Ping(p)),
        TungWsMsg::Pong(p) => Some(AxumWsMsg::Pong(p)),
        TungWsMsg::Close(cf) => Some(AxumWsMsg::Close(cf.map(|f| AxumCloseFrame {
            code: f.code.into(),
            reason: f.reason.as_str().into(),
        }))),
        TungWsMsg::Frame(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{DiskAssetProvider, GATE_COOKIE_NAME, start_loopback_gateway};
    use axum::Router;
    use axum::routing::{get, post};

    #[tokio::test]
    async fn gateway_enforces_loopback_csrf_captures_session_and_bridges_http_and_mse_ws() {
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream_listener.local_addr().unwrap();
        let expected_upstream_origin = format!("http://{upstream_addr}");

        let orig_for_login = expected_upstream_origin.clone();
        let upstream_app = Router::new()
            .route(
                "/api/auth/providers",
                get(|headers: HeaderMap| async move {
                    let authed = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.contains("ninjanvr_session=jwt_ok"));
                    axum::Json(json!({ "enabled": true, "authenticated": authed }))
                }),
            )
            .route(
                "/api/login",
                post(move |headers: HeaderMap| {
                    let expected = orig_for_login.clone();
                    async move {
                        let origin = headers
                            .get(header::ORIGIN)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if origin != expected {
                            return (StatusCode::FORBIDDEN, "CSRF origin mismatch").into_response();
                        }
                        let mut h = HeaderMap::new();
                        h.insert(
                            header::SET_COOKIE,
                            HeaderValue::from_static(
                                "ninjanvr_session=jwt_ok; Path=/; HttpOnly; SameSite=Lax",
                            ),
                        );
                        (StatusCode::OK, h, axum::Json(json!({ "success": true }))).into_response()
                    }
                }),
            )
            .route(
                "/exports/test.mp4",
                get(|headers: HeaderMap| async move {
                    if headers.get(header::RANGE).is_some() {
                        let mut h = HeaderMap::new();
                        h.insert(
                            header::CONTENT_RANGE,
                            HeaderValue::from_static("bytes 0-3/8"),
                        );
                        (StatusCode::PARTIAL_CONTENT, h, &b"ftyp"[..]).into_response()
                    } else {
                        (StatusCode::OK, &b"ftypmp42"[..]).into_response()
                    }
                }),
            )
            .route(
                "/live/mse/api/ws",
                get(|headers: HeaderMap, ws: WebSocketUpgrade| async move {
                    let authed = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.contains("ninjanvr_session=jwt_ok"));
                    if !authed {
                        return (StatusCode::UNAUTHORIZED, "missing cookie").into_response();
                    }
                    ws.on_upgrade(|mut sock| async move {
                        let _ = sock
                            .send(AxumWsMsg::Binary(bytes::Bytes::from_static(
                                b"\x00\x00\x00\x18ftypisom",
                            )))
                            .await;
                    })
                }),
            )
            .route(
                "/api/token-check",
                get(|headers: HeaderMap| async move {
                    let has_bearer = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        == Some("Bearer tok_readded");
                    let has_edge_cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.contains("__cf_bm=edge1"));
                    let mut h = HeaderMap::new();
                    h.insert(
                        header::SET_COOKIE,
                        HeaderValue::from_static("__cf_bm=edge1; Path=/; HttpOnly"),
                    );
                    (
                        StatusCode::OK,
                        h,
                        axum::Json(json!({
                            "has_bearer": has_bearer,
                            "has_edge_cookie": has_edge_cookie
                        })),
                    )
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(upstream_listener, upstream_app).await;
        });

        let nonce: u64 = rand::random();
        let tmp_dir = std::env::temp_dir().join(format!("ninjanvr-gw-test-{nonce}"));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::write(tmp_dir.join("index.html"), b"<html>NinjaNVR</html>").unwrap();

        let state = GatewayState::new(
            tmp_dir.join("desktop.json"),
            tmp_dir.join("vault.bin"),
            Arc::new(DiskAssetProvider::new(tmp_dir.clone())),
        )
        .unwrap();
        let gw_addr = start_loopback_gateway(state.clone()).await.unwrap();
        let gw_base = format!("http://{gw_addr}");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 1. Reject DNS-rebinding Host header and missing gate cookie
        let bad_host = client
            .get(format!("{gw_base}/__desktop/status"))
            .header(header::HOST, "evil.example:80")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);

        let no_cookie = client
            .get(format!("{gw_base}/__desktop/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(no_cookie.status(), StatusCode::UNAUTHORIZED);

        // 2. Single-use bootstrap nonce mints HttpOnly gate cookie; replay fails
        let boot_url = state.mint_bootstrap_url();
        let boot_resp = client.get(&boot_url).send().await.unwrap();
        assert_eq!(boot_resp.status(), StatusCode::SEE_OTHER);
        let raw_sc = boot_resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(raw_sc.contains(GATE_COOKIE_NAME) && raw_sc.contains("HttpOnly"));
        let gate_pair = raw_sc.split(';').next().unwrap().to_string();

        let replay = client.get(&boot_url).send().await.unwrap();
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);

        // 3. Cross-origin or missing-Origin CSRF mutation is blocked even with valid gate cookie
        let csrf_attempt = client
            .post(format!("{gw_base}/__desktop/profiles"))
            .header(header::COOKIE, &gate_pair)
            .header(header::ORIGIN, "https://attacker.example")
            .json(&json!({ "name": "X", "url": expected_upstream_origin }))
            .send()
            .await
            .unwrap();
        assert_eq!(csrf_attempt.status(), StatusCode::FORBIDDEN);

        let missing_origin = client
            .post(format!("{gw_base}/__desktop/profiles"))
            .header(header::COOKIE, &gate_pair)
            .json(&json!({ "name": "X", "url": expected_upstream_origin }))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_origin.status(), StatusCode::FORBIDDEN);

        let sfs_none = client
            .post(format!("{gw_base}/__desktop/profiles"))
            .header(header::COOKIE, &gate_pair)
            .header(header::ORIGIN, &gw_base)
            .header("sec-fetch-site", "none")
            .json(&json!({ "name": "X", "url": expected_upstream_origin }))
            .send()
            .await
            .unwrap();
        assert_eq!(sfs_none.status(), StatusCode::FORBIDDEN);

        // 4. Configure upstream profile; unauthenticated WS fails with HTTP 401 BEFORE 101 upgrade
        let save_resp = client
            .post(format!("{gw_base}/__desktop/profiles"))
            .header(header::COOKIE, &gate_pair)
            .header(header::ORIGIN, &gw_base)
            .json(&json!({
                "id": "lab1",
                "name": "Lab",
                "url": expected_upstream_origin,
                "api_token": "tok_old_secret",
                "activate": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(save_resp.status(), StatusCode::OK);

        let mut unauth_ws_req = format!("ws://{gw_addr}/live/mse/api/ws?src=front_door")
            .into_client_request()
            .unwrap();
        unauth_ws_req
            .headers_mut()
            .insert(header::COOKIE, HeaderValue::from_str(&gate_pair).unwrap());
        unauth_ws_req
            .headers_mut()
            .insert(header::ORIGIN, HeaderValue::from_str(&gw_base).unwrap());
        let unauth_err = tokio_tungstenite::connect_async(unauth_ws_req)
            .await
            .unwrap_err();
        assert!(
            matches!(unauth_err, TungError::Http(ref r) if r.status() == StatusCode::UNAUTHORIZED),
            "expected HTTP 401 before WS 101 upgrade, got: {unauth_err:?}"
        );

        // 5. Login via /api/login captures session cookie, clears stale api_token, enforces sandbox CSP
        let login_resp = client
            .post(format!("{gw_base}/api/login"))
            .header(header::COOKIE, &gate_pair)
            .header(header::ORIGIN, &gw_base)
            .send()
            .await
            .unwrap();
        assert_eq!(login_resp.status(), StatusCode::OK);
        assert!(
            login_resp.headers().get(header::SET_COOKIE).is_none(),
            "upstream session cookie must stay sealed in vault, never leaked downstream"
        );
        assert!(
            login_resp
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("sandbox;"),
            "proxied upstream responses must carry sandbox CSP"
        );

        let range_resp = client
            .get(format!("{gw_base}/exports/test.mp4"))
            .header(header::COOKIE, &gate_pair)
            .header(header::RANGE, "bytes=0-3")
            .send()
            .await
            .unwrap();
        assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(range_resp.bytes().await.unwrap().as_ref(), b"ftyp");

        let mut ws_req = format!("ws://{gw_addr}/live/mse/api/ws?src=front_door")
            .into_client_request()
            .unwrap();
        ws_req
            .headers_mut()
            .insert(header::COOKIE, HeaderValue::from_str(&gate_pair).unwrap());
        ws_req
            .headers_mut()
            .insert(header::ORIGIN, HeaderValue::from_str(&gw_base).unwrap());
        let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
        let first_frame = ws_stream.next().await.unwrap().unwrap();
        assert_eq!(
            first_frame,
            TungWsMsg::Binary(bytes::Bytes::from_static(b"\x00\x00\x00\x18ftypisom"))
        );

        // 6. Saving a new api_token clears old session cookies while still coexisting with reverse-proxy cookies
        let readded_resp = client
            .post(format!("{gw_base}/__desktop/profiles"))
            .header(header::COOKIE, &gate_pair)
            .header(header::ORIGIN, &gw_base)
            .json(&json!({
                "id": "lab1",
                "name": "Lab",
                "url": expected_upstream_origin,
                "api_token": "tok_readded",
                "activate": true
            }))
            .send()
            .await
            .unwrap();
        let readded_json: serde_json::Value = readded_resp.json().await.unwrap();
        assert_eq!(readded_json["profiles"][0]["has_api_token"], json!(true));
        assert_eq!(
            readded_json["profiles"][0]["has_session_cookies"],
            json!(false)
        );

        let tc1: serde_json::Value = client
            .get(format!("{gw_base}/api/token-check"))
            .header(header::COOKIE, &gate_pair)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(tc1["has_bearer"], json!(true));
        assert_eq!(tc1["has_edge_cookie"], json!(false));

        let tc2: serde_json::Value = client
            .get(format!("{gw_base}/api/token-check"))
            .header(header::COOKIE, &gate_pair)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            tc2,
            json!({ "has_bearer": true, "has_edge_cookie": true }),
            "reverse-proxy cookies must coexist with Authorization: Bearer"
        );

        // 7. Changing profile URL wipes saved api_token and session cookies so secrets never leak to new host
        let edited_resp = client
            .post(format!("{gw_base}/__desktop/profiles"))
            .header(header::COOKIE, &gate_pair)
            .header(header::ORIGIN, &gw_base)
            .json(&json!({
                "id": "lab1",
                "name": "Lab Moved",
                "url": "https://other.example.com:8971",
                "activate": false
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(edited_resp.status(), StatusCode::OK);
        let edited_json: serde_json::Value = edited_resp.json().await.unwrap();
        assert_eq!(edited_json["profiles"][0]["has_api_token"], json!(false));
        assert_eq!(
            edited_json["profiles"][0]["has_session_cookies"],
            json!(false)
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn sanitize_upstream_location_blocks_open_redirects_and_protocol_relative_paths() {
        let base = "https://nvr.example.com:8971";
        assert_eq!(
            sanitize_upstream_location("/live?cam=1", base).as_deref(),
            Some("/live?cam=1")
        );
        assert_eq!(
            sanitize_upstream_location("https://nvr.example.com:8971", base).as_deref(),
            Some("/")
        );
        assert_eq!(
            sanitize_upstream_location("https://nvr.example.com:8971/api/ok", base).as_deref(),
            Some("/api/ok")
        );
        assert_eq!(
            sanitize_upstream_location("https://nvr.example.com:8971?a=1", base).as_deref(),
            Some("/?a=1")
        );
        assert_eq!(
            sanitize_upstream_location("//evil.example/phish", base),
            None
        );
        assert_eq!(
            sanitize_upstream_location("https://nvr.example.com:8971//evil.example", base),
            None
        );
        assert_eq!(
            sanitize_upstream_location("https://evil.example/phish", base),
            None
        );
        assert_eq!(sanitize_upstream_location("/foo\\bar", base), None);
    }
}
