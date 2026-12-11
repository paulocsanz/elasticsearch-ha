//! Health server on `HEALTH_PORT` (default 8080).
//!
//! - `GET /health`: 200 once the node answers for its cluster and
//!   `ELASTIC_PASSWORD` is in effect, 503 before.
//! - `GET /role`: on a single node, 200 `{"role":"primary"}` when healthy: it
//!   has no other role, and the platform asks every database for it. In a
//!   cluster every node takes reads and writes and none is a primary; the
//!   route answers what the platform uses it for, which node a way back to a
//!   single node would keep. 200 on the first node while it holds a copy of
//!   every shard (cluster.rs), 503 on it otherwise and on every other node.
//! - `POST /tls/sign`: on the first node of a cluster, signs another node's
//!   certificate (tls.rs). 404 everywhere else.
//!
//! Healthy does not mean green. A node that answers has recovered its
//! cluster state and knows a master; an index whose shards are still
//! recovering, or cannot be placed, shows in the cluster's colour, which the
//! body of `/health` carries. A deployment is stopped when its health check
//! does not pass in time, and recovering the shards of a large volume takes
//! as long as the volume is large: gating on the colour would let the
//! platform kill a database for having data.

use crate::client::Client;
use crate::cluster;
use crate::tls::{SignError, SignRequest, Signer, SIGN_PATH};
use anyhow::{Context, Result};
use axum::{
    body::Bytes,
    extract::State,
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

/// What the node is to a cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Membership {
    /// One node on its own.
    Alone,
    /// The node a cluster grew from, by the name the cluster knows it by.
    First { node_name: String },
    /// Any other node of a cluster.
    Member,
}

/// How long an answer about what the first node holds is reused. The shard
/// list of a large cluster is not small, and several probes ask at once.
const HOLDS_FOR: Duration = Duration::from_secs(5);

pub struct AppState {
    /// Pid of the wrapper's child; 0 until it is spawned.
    pub child_pid: AtomicI32,
    /// Authenticated as the wrapper's own user.
    client: Client,
    /// True once `ELASTIC_PASSWORD` gets in (security.rs).
    password_applied: Arc<AtomicBool>,
    membership: Membership,
    signer: Option<Arc<Signer>>,
    /// The last answer of `holds_everything`, and when it was got.
    holds: Mutex<Option<(Instant, std::result::Result<(), String>)>>,
}

impl AppState {
    pub fn new(client: Client, password_applied: Arc<AtomicBool>) -> Self {
        Self {
            child_pid: AtomicI32::new(0),
            client,
            password_applied,
            membership: Membership::Alone,
            signer: None,
            holds: Mutex::new(None),
        }
    }

    pub fn in_cluster(mut self, membership: Membership, signer: Option<Arc<Signer>>) -> Self {
        self.membership = membership;
        self.signer = signer;
        self
    }

    /// Whether the node `name` holds a started copy of every shard; the
    /// error says what it lacks.
    async fn holds_everything(&self, name: &str) -> std::result::Result<(), String> {
        let mut last = self.holds.lock().await;
        if let Some((at, answer)) = last.as_ref() {
            if at.elapsed() < HOLDS_FOR {
                return answer.clone();
            }
        }
        let client = self.client.clone();
        let shards = tokio::spawn(async move { client.shards().await }).await;
        let answer = match shards {
            Ok(Ok(shards)) => match cluster::holds_everything(&shards, name) {
                (true, _) => Ok(()),
                (false, missing) => Err(format!(
                    "no started copy on this node of: {}",
                    missing.join(", ")
                )),
            },
            _ => Err("the shard list could not be read".to_string()),
        };
        *last = Some((Instant::now(), answer.clone()));
        answer
    }

    /// The cluster's colour when the node is ready for clients.
    pub async fn ready(&self) -> std::result::Result<String, &'static str> {
        if self.child_pid.load(Ordering::Relaxed) == 0 {
            return Err("elasticsearch starting");
        }
        let client = self.client.clone();
        // The request runs to its end in its own task. A prober that hangs
        // up early (HAProxy does) drops this handler, and a request dropped
        // halfway closes the socket while the server is still writing.
        let health = tokio::spawn(async move { client.cluster_health().await });
        let health = match health.await {
            Ok(Ok(health)) => health,
            _ => return Err("elasticsearch not answering"),
        };
        if !self.password_applied.load(Ordering::Relaxed) {
            return Err("applying the password");
        }
        Ok(health.status)
    }
}

async fn health(State(state): State<Arc<AppState>>) -> Response {
    match state.ready().await {
        Ok(cluster) => (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "ok", "cluster": cluster })),
        )
            .into_response(),
        Err(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "status": "unavailable", "reason": reason })),
        )
            .into_response(),
    }
}

async fn role(State(state): State<Arc<AppState>>) -> Response {
    let not = |role: &str, reason: &str| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "role": role, "reason": reason })),
        )
            .into_response()
    };
    if let Err(reason) = state.ready().await {
        return not("unknown", reason);
    }
    let primary = (
        StatusCode::OK,
        Json(serde_json::json!({ "role": "primary" })),
    )
        .into_response();
    match &state.membership {
        Membership::Alone => primary,
        Membership::Member => not("replica", "not the first node of the cluster"),
        Membership::First { node_name } => match state.holds_everything(node_name).await {
            Ok(()) => primary,
            Err(reason) => not("replica", &reason),
        },
    }
}

/// Sign another node's certificate. Only the first node of a cluster has a
/// signer; on every other server the route does not exist.
async fn sign(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(signer) = state.signer.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let shown = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok());
    if !signer.authorized(shown) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(request) = serde_json::from_slice::<SignRequest>(&body) else {
        return (StatusCode::BAD_REQUEST, "not a signing request").into_response();
    };
    // `openssl` is a process: off the async threads.
    match tokio::task::spawn_blocking(move || signer.sign(&request)).await {
        Ok(Ok(signed)) => Json(signed).into_response(),
        Ok(Err(SignError::Refused(why))) => (StatusCode::BAD_REQUEST, why).into_response(),
        Ok(Err(SignError::Failed(e))) => {
            warn!(error = %format!("{e:#}"), "could not sign a node's certificate");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/role", get(role))
        .route(SIGN_PATH, post(sign))
        .with_state(state)
}

async fn serve(health_port: u16, state: Arc<AppState>) -> Result<()> {
    let addr = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0], health_port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .context("health server bind failed")?;
    info!(port = health_port, "health server listening");
    axum::serve(listener, router(state))
        .await
        .context("health server exited")
}

pub async fn run_forever(health_port: u16, state: Arc<AppState>) {
    loop {
        if let Err(e) = serve(health_port, state.clone()).await {
            error!(error = %format!("{e:#}"), "health server failed, restarting it");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for the node: answers cluster health with `colour`.
    async fn fake_node(colour: Option<&'static str>) -> String {
        async fn answer(State(colour): State<Option<&'static str>>) -> Response {
            match colour {
                Some(colour) => Json(serde_json::json!({ "status": colour, "number_of_nodes": 1 }))
                    .into_response(),
                None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        let router = Router::new()
            .route("/_cluster/health", get(answer))
            .with_state(colour);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        base
    }

    async fn probe(state: Arc<AppState>, path: &str) -> (StatusCode, serde_json::Value) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });
        let response = reqwest::get(format!("http://{addr}{path}")).await.unwrap();
        let status = response.status();
        (
            status,
            serde_json::from_str(&response.text().await.unwrap()).unwrap(),
        )
    }

    fn state(base: &str, spawned: bool, applied: bool) -> Arc<AppState> {
        let state = AppState::new(
            Client::at(base, "u", "p"),
            Arc::new(AtomicBool::new(applied)),
        );
        if spawned {
            state.child_pid.store(42, Ordering::Relaxed);
        }
        Arc::new(state)
    }

    #[tokio::test]
    async fn before_the_server_is_spawned_both_probes_answer_503() {
        let base = fake_node(Some("green")).await;
        let (status, body) = probe(state(&base, false, true), "/health").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["reason"], "elasticsearch starting");
        assert_eq!(
            probe(state(&base, false, true), "/role").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_node_that_does_not_answer_is_not_healthy() {
        let base = fake_node(None).await;
        let (status, body) = probe(state(&base, true, true), "/health").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["reason"], "elasticsearch not answering");
    }

    #[tokio::test]
    async fn healthy_waits_for_the_password() {
        let base = fake_node(Some("green")).await;
        let (status, body) = probe(state(&base, true, false), "/health").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["reason"], "applying the password");
    }

    #[tokio::test]
    async fn a_node_that_answers_is_healthy_whatever_the_colour() {
        for colour in ["green", "yellow", "red"] {
            let base = fake_node(Some(colour)).await;
            let (status, body) = probe(state(&base, true, true), "/health").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                body,
                serde_json::json!({ "status": "ok", "cluster": colour })
            );
            let (status, body) = probe(state(&base, true, true), "/role").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, serde_json::json!({ "role": "primary" }));
        }
    }
}
