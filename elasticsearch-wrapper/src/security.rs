//! The password of the `elastic` user, and the identity the wrapper itself
//! uses.
//!
//! **The wrapper's own user.** The health probe and the password step need
//! to authenticate whatever the customer's password is, was, or was changed
//! to behind the wrapper's back. Before the server starts the wrapper adds a
//! user of its own to the file realm (`config/users`), with a password made
//! for this start and kept in memory only. The file lives in the container,
//! not on the volume, so nothing of it outlives the container.
//!
//! **`ELASTIC_PASSWORD` is what the variable says, at every start.** The
//! image hands the variable to the server as the *bootstrap* password, which
//! the server honours only while `elastic` has no password stored in its
//! security index. Once one is stored (through Kibana, or the API), a new
//! value of the variable would be ignored. So once the server answers, the
//! wrapper checks that the variable's value gets in, and when it does not,
//! stores it through the API. `/health` is 503 until then: a service that
//! reads the variable must not be sent to a server that refuses it.

use crate::client::Client;
use crate::config::{HOME, SERVER_GID, SERVER_UID};
use anyhow::{bail, Context, Result};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

pub const WRAPPER_USER: &str = "railway-wrapper";
pub const ELASTIC_USER: &str = "elastic";
const USERS_TOOL: &str = "/usr/share/elasticsearch/bin/elasticsearch-users";
const USERS_FILE: &str = "/usr/share/elasticsearch/config/users";

/// 24 random bytes, in hex.
pub fn random_secret() -> Result<String> {
    let mut bytes = [0u8; 24];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("cannot read /dev/urandom")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether the file realm already lists `user` (a container that restarts
/// keeps its filesystem).
fn listed(users_file: &str, user: &str) -> bool {
    users_file
        .lines()
        .any(|line| line.split(':').next() == Some(user))
}

/// Give the wrapper's user `password` in the file realm, as a superuser.
/// Runs the image's own tool, as the user the server runs as.
pub fn ensure_wrapper_user(password: &str, drop_privileges: bool) -> Result<()> {
    let existing = std::fs::read_to_string(Path::new(USERS_FILE)).unwrap_or_default();
    let mut command = Command::new(USERS_TOOL);
    if listed(&existing, WRAPPER_USER) {
        command.args(["passwd", WRAPPER_USER, "-p", password]);
    } else {
        command.args(["useradd", WRAPPER_USER, "-p", password, "-r", "superuser"]);
    }
    command.current_dir(HOME);
    if drop_privileges {
        command.uid(SERVER_UID).gid(SERVER_GID);
    }
    let output = command
        .output()
        .with_context(|| format!("failed to run {USERS_TOOL}"))?;
    if !output.status.success() {
        bail!(
            "{USERS_TOOL} failed: {}",
            String::from_utf8_lossy(&output.stderr)
                .trim()
                .chars()
                .take(400)
                .collect::<String>()
        );
    }
    Ok(())
}

/// Makes the stored password of `elastic` the one the variable holds.
pub struct PasswordStep {
    /// Authenticated as the wrapper's own user.
    client: Client,
    password: String,
    applied: Arc<AtomicBool>,
}

impl PasswordStep {
    pub fn new(client: Client, password: &str, applied: Arc<AtomicBool>) -> Self {
        Self {
            client,
            password: password.to_string(),
            applied,
        }
    }

    /// One attempt. `Ok(true)` once the variable's value gets in.
    pub async fn step(&self) -> Result<bool> {
        match self
            .client
            .authenticates(ELASTIC_USER, &self.password)
            .await
        {
            Some(true) => Ok(true),
            // Not ready to say: the node is starting, or the security index
            // has not recovered yet.
            None => Ok(false),
            Some(false) => {
                self.client
                    .set_password(ELASTIC_USER, &self.password)
                    .await?;
                info!("the stored password of elastic differed from ELASTIC_PASSWORD and was replaced by it");
                Ok(false)
            }
        }
    }

    pub async fn run(self) {
        let mut failures = 0u32;
        loop {
            match self.step().await {
                Ok(true) => {
                    self.applied.store(true, Ordering::Relaxed);
                    info!("ELASTIC_PASSWORD is in effect");
                    return;
                }
                Ok(false) => {}
                Err(e) => {
                    failures += 1;
                    // The first ones are the security index still recovering.
                    if failures % 15 == 5 {
                        warn!(error = %format!("{e:#}"), "could not store ELASTIC_PASSWORD yet");
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_long_and_differs_every_time() {
        let a = random_secret().unwrap();
        assert_eq!(a.len(), 48);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, random_secret().unwrap());
    }

    /// A stand-in server: `elastic` is refused until a password is stored.
    async fn fake_server(stored: Arc<AtomicBool>, answers: bool) -> String {
        use axum::{
            extract::State,
            http::StatusCode,
            routing::{get, post},
            Router,
        };
        async fn authenticate(
            State((stored, answers)): State<(Arc<AtomicBool>, bool)>,
        ) -> StatusCode {
            match (answers, stored.load(Ordering::Relaxed)) {
                (false, _) => StatusCode::SERVICE_UNAVAILABLE,
                (true, true) => StatusCode::OK,
                (true, false) => StatusCode::UNAUTHORIZED,
            }
        }
        async fn store(
            State((stored, _)): State<(Arc<AtomicBool>, bool)>,
            body: String,
        ) -> StatusCode {
            assert_eq!(body, r#"{"password":"from-the-variable"}"#);
            stored.store(true, Ordering::Relaxed);
            StatusCode::OK
        }
        let router = Router::new()
            .route("/_security/_authenticate", get(authenticate))
            .route("/_security/user/elastic/_password", post(store))
            .with_state((stored, answers));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        base
    }

    #[tokio::test]
    async fn a_refused_password_is_stored_and_then_gets_in() {
        let stored = Arc::new(AtomicBool::new(false));
        let base = fake_server(stored.clone(), true).await;
        let applied = Arc::new(AtomicBool::new(false));
        let step = PasswordStep::new(
            Client::at(&base, WRAPPER_USER, "x"),
            "from-the-variable",
            applied,
        );
        assert!(!step.step().await.unwrap());
        assert!(stored.load(Ordering::Relaxed));
        assert!(step.step().await.unwrap());
    }

    #[tokio::test]
    async fn nothing_is_stored_while_the_server_cannot_say() {
        let stored = Arc::new(AtomicBool::new(false));
        let base = fake_server(stored.clone(), false).await;
        let applied = Arc::new(AtomicBool::new(false));
        let step = PasswordStep::new(
            Client::at(&base, WRAPPER_USER, "x"),
            "from-the-variable",
            applied,
        );
        assert!(!step.step().await.unwrap());
        assert!(!stored.load(Ordering::Relaxed));
    }

    #[test]
    fn a_user_is_found_by_its_whole_name() {
        let file = "other:$2a$10$abc\nrailway-wrapper:$2a$10$def\n";
        assert!(listed(file, "railway-wrapper"));
        assert!(listed(file, "other"));
        assert!(!listed(file, "railway"));
        assert!(!listed("", "railway-wrapper"));
    }
}
