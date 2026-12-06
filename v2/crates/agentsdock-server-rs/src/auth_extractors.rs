//! Compile-time Axum `FromRequestParts` authentication extractors delegating to
//! `auth_middleware`'s native auth realms.

use crate::auth_middleware::{
    check_plain_http_auth, has_query_token, require_native_admin_control,
    require_secure_peer_control, ApiError,
};
use crate::store::ServerStore;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use std::sync::Arc;

/// Implemented by router state types that carry a [`ServerStore`], enabling
/// compile-time auth extractors across standalone and composite sub-routers.
pub trait HasServerStore {
    fn server_store(&self) -> &ServerStore;
}

impl HasServerStore for Arc<ServerStore> {
    fn server_store(&self) -> &ServerStore {
        self.as_ref()
    }
}

impl HasServerStore for ServerStore {
    fn server_store(&self) -> &ServerStore {
        self
    }
}

/// Extracts and percent-decodes the first non-empty `?token=` query parameter, if present.
pub fn extract_query_token(raw_query: Option<&str>) -> Option<String> {
    let query = raw_query?;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k.eq_ignore_ascii_case("token") {
            let decoded = percent_decode_query_value(v);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

fn percent_decode_query_value(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(val) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Standard plain-HTTP auth extractor delegating to [`check_plain_http_auth`].
/// Accepts `Authorization: Bearer`, `X-AgentsDock-Token`, `X-ZenithDock-Token`, or `?token=`,
/// and NEVER accepts `Sec-WebSocket-Protocol`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlainHttpAuth;

#[axum::async_trait]
impl<S> FromRequestParts<S> for PlainHttpAuth
where
    S: HasServerStore + Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let store = state.server_store();
        let expected = store.has_auth_token().then(|| store.auth_token());
        let query_token = extract_query_token(parts.uri.query());
        check_plain_http_auth(expected, &parts.headers, query_token.as_deref())?;
        Ok(Self)
    }
}

/// Native admin control extractor (Realm 1) delegating to [`require_native_admin_control`].
/// Rejects browser ambient `Origin`/`Cookie`/`Sec-Fetch-*`, `OPTIONS`, `?token=`, `Authorization`,
/// and duplicate tokens; requires a single `X-AgentsDock-Token` or `X-ZenithDock-Token`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HubAdminAuth;

#[axum::async_trait]
impl<S> FromRequestParts<S> for HubAdminAuth
where
    S: HasServerStore + Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        require_native_admin_control(
            state.server_store(),
            &parts.method,
            &parts.headers,
            parts.uri.query(),
        )?;
        Ok(Self)
    }
}

/// Secure peer control extractor (Realm 2) delegating to [`require_secure_peer_control`].
/// Requires a single `X-AgentsDock-Token` and rejects `X-ZenithDock-Token`, `Cookie`, `?token=`,
/// browser CSRF headers, and `OPTIONS`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SecurePeerAuth;

#[axum::async_trait]
impl<S> FromRequestParts<S> for SecurePeerAuth
where
    S: HasServerStore + Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        require_secure_peer_control(
            state.server_store(),
            &parts.method,
            &parts.headers,
            parts.uri.query(),
        )?;
        Ok(Self)
    }
}

/// Composable extractor that rejects any request carrying a `?token=` query parameter.
/// Pair ahead of [`PlainHttpAuth`] on routes that require header-only credentials.
#[derive(Debug, Clone, Copy, Default)]
pub struct OptionalQueryTokenBlocked;

#[axum::async_trait]
impl<S> FromRequestParts<S> for OptionalQueryTokenBlocked
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if has_query_token(parts.uri.query()) {
            return Err(ApiError::unauthorized());
        }
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde_json::{json, Value};

    fn test_store(token: &str) -> (Arc<ServerStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("extractors.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), token.into()).unwrap());
        (store, dir)
    }

    async fn spawn(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn plain_admin_peer_and_query_block_extractors_enforce_realms() {
        let (store, _dir) = test_store("secret-tok");
        let app = Router::new()
            .route(
                "/plain",
                get(|_auth: PlainHttpAuth| async { Json(json!({ "ok": true })) }),
            )
            .route(
                "/header-only",
                get(
                    |_no_q: OptionalQueryTokenBlocked, _auth: PlainHttpAuth| async {
                        Json(json!({ "ok": true }))
                    },
                ),
            )
            .route(
                "/admin",
                post(|_auth: HubAdminAuth| async { Json(json!({ "ok": true })) }),
            )
            .route(
                "/peer",
                post(|_auth: SecurePeerAuth| async { Json(json!({ "ok": true })) }),
            )
            .with_state(store);

        let base = spawn(app).await;
        let cli = reqwest::Client::new();

        // PlainHttpAuth: missing -> 401 with canonical FastAPI envelope
        let r = cli.get(format!("{base}/plain")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(r.json::<Value>().await.unwrap()["detail"], "unauthorized");

        // PlainHttpAuth: rejects Sec-WebSocket-Protocol
        let r = cli
            .get(format!("{base}/plain"))
            .header("Sec-WebSocket-Protocol", "agentsdock-token.c2VjcmV0LXRvaw")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // PlainHttpAuth: accepts Bearer, lowercase bearer, X-AgentsDock-Token, X-ZenithDock-Token, ?token=
        for (hdr, val) in [
            ("Authorization", "Bearer secret-tok"),
            ("Authorization", "bearer secret-tok"),
            ("X-AgentsDock-Token", "secret-tok"),
            ("X-ZenithDock-Token", "secret-tok"),
        ] {
            let r = cli.get(format!("{base}/plain")).header(hdr, val).send().await.unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        let r = cli.get(format!("{base}/plain?token=secret-tok")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // OptionalQueryTokenBlocked + PlainHttpAuth rejects ?token= even with valid token
        let r = cli.get(format!("{base}/header-only?token=secret-tok")).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = cli
            .get(format!("{base}/header-only"))
            .header("X-AgentsDock-Token", "secret-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        // HubAdminAuth: rejects Authorization, ?token=, Origin/Cookie/Sec-Fetch-*; accepts single X-AgentsDock-Token / X-ZenithDock-Token
        assert_eq!(
            cli.post(format!("{base}/admin"))
                .header("Authorization", "Bearer secret-tok")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            cli.post(format!("{base}/admin?token=secret-tok"))
                .header("X-AgentsDock-Token", "secret-tok")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            cli.post(format!("{base}/admin"))
                .header("X-AgentsDock-Token", "secret-tok")
                .header("Origin", "https://evil.example")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            cli.post(format!("{base}/admin"))
                .header("X-AgentsDock-Token", "secret-tok")
                .header("Sec-Fetch-Site", "cross-site")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            cli.post(format!("{base}/admin"))
                .header("X-ZenithDock-Token", "secret-tok")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );

        // SecurePeerAuth: rejects X-ZenithDock-Token, accepts single X-AgentsDock-Token
        assert_eq!(
            cli.post(format!("{base}/peer"))
                .header("X-ZenithDock-Token", "secret-tok")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            cli.post(format!("{base}/peer"))
                .header("X-AgentsDock-Token", "secret-tok")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn unauthenticated_mode_allows_plain_and_blocks_admin_peer_503() {
        let (store, _dir) = test_store("");
        let app = Router::new()
            .route("/plain", get(|_auth: PlainHttpAuth| async { StatusCode::OK }))
            .route("/admin", post(|_auth: HubAdminAuth| async { StatusCode::OK }))
            .route("/peer", post(|_auth: SecurePeerAuth| async { StatusCode::OK }))
            .with_state(store);

        let base = spawn(app).await;
        let cli = reqwest::Client::new();
        assert_eq!(cli.get(format!("{base}/plain")).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(cli.post(format!("{base}/admin")).send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(cli.post(format!("{base}/peer")).send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn composite_routers_enforce_plain_http_auth_at_extraction_time() {
        let (store, dir) = test_store("comp-secret");
        let app = Router::new()
            .merge(crate::pins_api::router_with_state_dir(store.clone(), dir.path().to_path_buf()))
            .merge(crate::surfaces_folders::router_with_state_dir(store.clone(), dir.path().to_path_buf()))
            .merge(crate::files_api::router_with_state_dir(store.clone(), dir.path().to_path_buf()));

        let base = spawn(app).await;
        let cli = reqwest::Client::new();

        for path in [
            "/api/folders/order",
            "/api/surfaces",
            "/api/sessions/nonexistent/pins",
            "/api/sessions/nonexistent/files",
        ] {
            let unauth = cli.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "missing auth on {path}");
            assert_eq!(unauth.json::<Value>().await.unwrap()["detail"], "unauthorized");

            let authed = cli
                .get(format!("{base}{path}"))
                .header("Authorization", "Bearer comp-secret")
                .send()
                .await
                .unwrap();
            assert_ne!(authed.status(), StatusCode::UNAUTHORIZED, "valid auth on {path}");
        }
    }
}
