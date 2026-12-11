//! Requests the wrapper makes to its own server, over loopback HTTP.

use crate::config::HTTP_PORT;
use anyhow::{bail, Context, Result};
use reqwest::StatusCode;
use serde::Deserialize;
use std::time::Duration;

#[derive(Clone)]
pub struct Client {
    base: String,
    user: String,
    password: String,
    http: reqwest::Client,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct ClusterHealth {
    /// `green`, `yellow` or `red`.
    pub status: String,
    pub number_of_nodes: u32,
}

/// The index the server keeps users, roles and stored passwords in.
#[derive(Debug, PartialEq)]
pub enum SecurityIndex {
    /// The cluster state is not recovered, or the index has no primary yet.
    NotLoaded,
    /// The state is recovered and there is no such index: nothing was ever
    /// stored. The server creates it on its own a few seconds into a first
    /// boot, and `elastic` is refused with a 503 while it does.
    Absent,
    Loaded,
}

/// One copy of one shard, as `_cat/shards` lists it.
#[derive(Debug, Deserialize, PartialEq, Clone)]
pub struct ShardCopy {
    pub index: String,
    pub shard: String,
    /// `STARTED`, `INITIALIZING`, `RELOCATING` or `UNASSIGNED`.
    pub state: String,
    /// The name of the node holding it; none while it is unassigned.
    pub node: Option<String>,
}

impl Client {
    pub fn new(user: &str, password: &str) -> Self {
        Self::at(&format!("http://127.0.0.1:{HTTP_PORT}"), user, password)
    }

    pub fn at(base: &str, user: &str, password: &str) -> Self {
        Self {
            base: base.to_string(),
            user: user.to_string(),
            password: password.to_string(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                // No connection is kept between two requests: a server told
                // to stop waits for every open connection, an idle one too.
                .pool_max_idle_per_host(0)
                .build()
                .expect("a plain HTTP client always builds"),
        }
    }

    /// What the node says about its cluster. An answer means the node is up
    /// and knows a master; the colour says whether every shard has a home.
    pub async fn cluster_health(&self) -> Result<ClusterHealth> {
        let url = format!(
            "{}/_cluster/health?master_timeout=1s&filter_path=status,number_of_nodes",
            self.base
        );
        let response = self
            .http
            .get(url)
            .basic_auth(&self.user, Some(&self.password))
            .send()
            .await
            .context("the server did not answer")?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("cluster health answered {status}");
        }
        serde_json::from_str(&body).context("unexpected cluster health answer")
    }

    /// Every copy of every shard of the cluster.
    pub async fn shards(&self) -> Result<Vec<ShardCopy>> {
        let url = format!(
            "{}/_cat/shards?format=json&h=index,shard,state,node&master_timeout=2s",
            self.base
        );
        let response = self
            .http
            .get(url)
            .basic_auth(&self.user, Some(&self.password))
            .send()
            .await
            .context("the server did not answer")?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("the shard list answered {status}");
        }
        serde_json::from_str(&body).context("unexpected shard list")
    }

    /// Where the server is with what it stores about users. `None` when it
    /// could not say.
    ///
    /// For a moment after a restart the cluster state is not recovered, the
    /// security index looks absent, and `elastic` is checked against the
    /// bootstrap password instead of the stored one: an answer about a
    /// password is worth nothing before `Loaded`.
    pub async fn security_index(&self) -> Option<SecurityIndex> {
        // A state that is not recovered and an index whose primary is not
        // started are both "red"; no index at all is "green" with no shard.
        let url = format!(
            "{}/_cluster/health/.security*?expand_wildcards=open,hidden&master_timeout=1s\
             &filter_path=status,active_primary_shards",
            self.base
        );
        let response = self
            .http
            .get(url)
            .basic_auth(&self.user, Some(&self.password))
            .send()
            .await
            .ok()?;
        let status = response.status();
        let body = response.text().await.ok()?;
        if !status.is_success() {
            return None;
        }
        #[derive(Deserialize)]
        struct Health {
            status: String,
            active_primary_shards: u32,
        }
        let health: Health = serde_json::from_str(&body).ok()?;
        Some(
            match (health.status.as_str(), health.active_primary_shards) {
                ("red", _) => SecurityIndex::NotLoaded,
                (_, 0) => SecurityIndex::Absent,
                _ => SecurityIndex::Loaded,
            },
        )
    }

    /// Whether `user` gets in with `password`: `Some(true)` or `Some(false)`
    /// when the server decided, `None` when it could not say yet.
    pub async fn authenticates(&self, user: &str, password: &str) -> Option<bool> {
        let url = format!("{}/_security/_authenticate", self.base);
        let response = self
            .http
            .get(url)
            .basic_auth(user, Some(password))
            .send()
            .await
            .ok()?;
        let status = response.status();
        // Read to the end: a response dropped halfway is logged by the server.
        let _ = response.bytes().await;
        match status {
            StatusCode::OK => Some(true),
            StatusCode::UNAUTHORIZED => Some(false),
            _ => None,
        }
    }

    /// Set the stored password of a built-in or native user.
    pub async fn set_password(&self, user: &str, password: &str) -> Result<()> {
        let url = format!("{}/_security/user/{user}/_password", self.base);
        let response = self
            .http
            .post(url)
            .basic_auth(&self.user, Some(&self.password))
            .header("Content-Type", "application/json")
            .body(serde_json::json!({ "password": password }).to_string())
            .send()
            .await
            .context("the server did not answer")?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "the server answered {status}: {}",
                body.chars().take(300).collect::<String>()
            );
        }
        Ok(())
    }
}
