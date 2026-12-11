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
