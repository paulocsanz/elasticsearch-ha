//! Certificates for the transport port, in a cluster.
//!
//! Nodes of a cluster talk to each other on 9300, and with security on the
//! server refuses to form a cluster of more than one node unless that port
//! speaks TLS. The certificate is also the only thing a node shows to be let
//! in: whoever holds one signed by the cluster's CA can join and read every
//! shard. HTTP on 9200 stays plain, as on a single node.
//!
//! There is one CA, on the first node's volume. That node signs for the
//! others (`Signer`, served on the health port): each of them makes its own
//! key, sends a signing request and keeps the answer on its volume
//! (`ensure_member`). The CA key never leaves the first node.
//!
//! A node cannot join without its certificate, so unlike a server that can
//! start alone it waits for the first node to sign, for as long as it takes.
//! On every later start it has the certificate on its volume and waits for
//! nobody.
//!
//! The server only reads certificates from its configuration directory,
//! which is in the container: the files are kept on the volume and copied
//! there at every start (`install`).
//!
//! Generation shells out to `openssl`, which the Dockerfile installs.

use crate::config::is_hostname;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

/// Under the wrapper's own directory on the volume.
pub const DIR: &str = "tls";
/// Under the server's configuration directory; the settings name the files
/// relative to it.
pub const INSTALLED_DIR: &str = "railway-tls";
pub const SIGN_PATH: &str = "/tls/sign";
const CA_DAYS: u32 = 3650;
const RENEW_BEFORE_SECS: u64 = 30 * 24 * 60 * 60;
const MAX_CSR_BYTES: usize = 16 * 1024;
const MAX_HOSTNAMES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl TlsFiles {
    fn in_dir(dir: &Path) -> Self {
        Self {
            ca: dir.join("ca.crt"),
            cert: dir.join("node.crt"),
            key: dir.join("node.key"),
        }
    }

    fn all_exist(&self) -> bool {
        [&self.ca, &self.cert, &self.key].iter().all(|f| f.exists())
    }
}

/// What the node certificate on the volume was issued for.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Issued {
    hostnames: Vec<String>,
    not_after_unix: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn needs_reissue(issued: Option<&Issued>, hostnames: &[String], now: u64) -> bool {
    match issued {
        None => true,
        Some(issued) => {
            issued.hostnames != hostnames || issued.not_after_unix < now + RENEW_BEFORE_SECS
        }
    }
}

fn read_issued(path: &Path) -> Option<Issued> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn record_issued(dir: &Path, hostnames: &[String], days: u32) -> Result<()> {
    let record = Issued {
        hostnames: hostnames.to_vec(),
        not_after_unix: unix_now() + u64::from(days) * 24 * 60 * 60,
    };
    std::fs::write(dir.join("issued.json"), serde_json::to_vec(&record)?)
        .context("failed to record the issued certificate")
}

fn private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to restrict {}", dir.display()))
}

/// The first node: the CA and a certificate of its own signed by it.
pub fn ensure_first(dir: &Path, hostnames: &[String], cert_days: u32) -> Result<TlsFiles> {
    private_dir(dir)?;
    let files = TlsFiles::in_dir(dir);
    let ca_key = dir.join("ca.key");
    if !files.ca.exists() || !ca_key.exists() {
        generate_ca(&files.ca, &ca_key)?;
        info!("generated the cluster's certificate authority");
    }
    let issued = read_issued(&dir.join("issued.json"));
    if !files.all_exist() || needs_reissue(issued.as_ref(), hostnames, unix_now()) {
        let key_tmp = dir.join("node.key.tmp");
        let cert_tmp = dir.join("node.crt.tmp");
        let csr = dir.join("node.csr");
        let ext = dir.join("node.ext");
        std::fs::write(&ext, extensions(hostnames))
            .context("failed to write the extension file")?;
        new_key_and_request(&key_tmp, &csr, common_name(hostnames))?;
        sign_request(&csr, &ext, &files.ca, &ca_key, &cert_tmp, cert_days)?;
        // No record while the pair is replaced: a start that finds it half
        // replaced issues again.
        let _ = std::fs::remove_file(dir.join("issued.json"));
        std::fs::rename(&key_tmp, &files.key).context("failed to install the node key")?;
        std::fs::rename(&cert_tmp, &files.cert).context("failed to install the certificate")?;
        let _ = std::fs::remove_file(&csr);
        let _ = std::fs::remove_file(&ext);
        record_issued(dir, hostnames, cert_days)?;
        info!(
            ?hostnames,
            days = cert_days,
            "issued this node's certificate"
        );
    }
    Ok(files)
}

/// Where a node other than the first has its certificate signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterCa {
    /// The first node, on the private network.
    pub host: String,
    pub port: u16,
    pub token: String,
}

/// A node other than the first: a certificate from the cluster's CA, asked
/// for until the first node signs.
pub async fn ensure_member(dir: &Path, hostnames: &[String], ca: &ClusterCa) -> Result<TlsFiles> {
    private_dir(dir)?;
    let files = TlsFiles::in_dir(dir);
    let issued = read_issued(&dir.join("issued.json"));
    if files.all_exist() && !needs_reissue(issued.as_ref(), hostnames, unix_now()) {
        return Ok(files);
    }
    // One the cluster signed before still lets the node in when it is only
    // close to its end or names an old hostname: asked for again a few
    // times, and used when the first node is not there to sign.
    let usable = files.all_exist() && issued.is_some();
    let mut attempts = 0u32;
    let mut wait = Duration::from_secs(2);
    loop {
        match request_certificate(dir, hostnames, ca).await {
            Ok(()) => return Ok(files),
            Err(e) => {
                attempts += 1;
                if usable && attempts >= 3 {
                    warn!(
                        error = %format!("{e:#}"), host = %ca.host,
                        "no new certificate from the first node, starting with the one on the volume"
                    );
                    return Ok(files);
                }
                if attempts % 10 == 1 {
                    warn!(
                        error = %format!("{e:#}"), host = %ca.host,
                        "waiting for the first node to sign this node's certificate"
                    );
                }
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(15));
    }
}

/// A new key, signed by the first node, installed in place of the pair on
/// the volume.
async fn request_certificate(dir: &Path, hostnames: &[String], ca: &ClusterCa) -> Result<()> {
    let key_tmp = dir.join("node.key.tmp");
    let cert_tmp = dir.join("node.crt.tmp");
    let ca_tmp = dir.join("ca.crt.tmp");
    let csr = dir.join("node.csr");
    new_key_and_request(&key_tmp, &csr, common_name(hostnames))?;
    let request = SignRequest {
        csr: std::fs::read_to_string(&csr).context("failed to read the request")?,
        hostnames: hostnames.to_vec(),
    };
    let _ = std::fs::remove_file(&csr);

    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("failed to build the HTTP client")?
        .post(format!("http://{}:{}{SIGN_PATH}", ca.host, ca.port))
        .bearer_auth(&ca.token)
        .body(serde_json::to_vec(&request)?)
        .send()
        .await
        .context("the first node did not answer")?;
    if !response.status().is_success() {
        bail!("the first node answered {}", response.status());
    }
    let body = response.bytes().await.context("the answer was cut short")?;
    let signed: Signed =
        serde_json::from_slice(&body).context("the answer is not a certificate")?;

    // Checked before anything is replaced: a pair that does not match would
    // keep the server from starting.
    std::fs::write(&cert_tmp, &signed.certificate).context("failed to write the certificate")?;
    std::fs::write(&ca_tmp, &signed.ca).context("failed to write the CA")?;
    openssl(&[
        "verify",
        "-CAfile",
        &ca_tmp.to_string_lossy(),
        &cert_tmp.to_string_lossy(),
    ])?;
    let of_cert = openssl(&[
        "x509",
        "-in",
        &cert_tmp.to_string_lossy(),
        "-noout",
        "-pubkey",
    ])?;
    let of_key = openssl(&["pkey", "-in", &key_tmp.to_string_lossy(), "-pubout"])?;
    if of_cert != of_key {
        bail!("the signed certificate is for another key");
    }

    let files = TlsFiles::in_dir(dir);
    let _ = std::fs::remove_file(dir.join("issued.json"));
    std::fs::rename(&ca_tmp, &files.ca).context("failed to install the CA")?;
    std::fs::rename(&key_tmp, &files.key).context("failed to install the node key")?;
    std::fs::rename(&cert_tmp, &files.cert).context("failed to install the certificate")?;
    record_issued(dir, hostnames, signed.days)?;
    info!(
        ?hostnames,
        days = signed.days,
        "installed a certificate from the cluster's CA"
    );
    Ok(())
}

/// Copy the three files the server reads into its configuration directory,
/// readable by `owner` alone. The CA key stays where it is.
pub fn install(files: &TlsFiles, config_dir: &Path, owner: Option<(u32, u32)>) -> Result<()> {
    let target = config_dir.join(INSTALLED_DIR);
    std::fs::create_dir_all(&target)
        .with_context(|| format!("failed to create {}", target.display()))?;
    let chown = |path: &Path| -> Result<()> {
        if let Some((uid, gid)) = owner {
            std::os::unix::fs::chown(path, Some(uid), Some(gid))
                .with_context(|| format!("failed to chown {}", path.display()))?;
        }
        Ok(())
    };
    chown(&target)?;
    for (source, name, mode) in [
        (&files.ca, "ca.crt", 0o644),
        (&files.cert, "node.crt", 0o644),
        (&files.key, "node.key", 0o600),
    ] {
        let to = target.join(name);
        let tmp = target.join(format!("{name}.tmp"));
        std::fs::copy(source, &tmp)
            .with_context(|| format!("failed to copy {}", source.display()))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("failed to restrict {}", tmp.display()))?;
        chown(&tmp)?;
        std::fs::rename(&tmp, &to)
            .with_context(|| format!("failed to install {}", to.display()))?;
    }
    Ok(())
}

fn common_name(hostnames: &[String]) -> &str {
    hostnames.first().map_or("localhost", String::as_str)
}

fn generate_ca(ca: &Path, ca_key: &Path) -> Result<()> {
    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        &ca_key.to_string_lossy(),
        "-out",
        &ca.to_string_lossy(),
        "-days",
        &CA_DAYS.to_string(),
        "-subj",
        "/CN=Railway Elasticsearch cluster CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ])?;
    std::fs::set_permissions(ca_key, std::fs::Permissions::from_mode(0o600))
        .context("failed to restrict the CA key")
}

/// A new private key and a signing request for it.
fn new_key_and_request(key: &Path, csr: &Path, common_name: &str) -> Result<()> {
    openssl(&[
        "req",
        "-new",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        &key.to_string_lossy(),
        "-out",
        &csr.to_string_lossy(),
        "-subj",
        &format!("/CN={common_name}"),
    ])?;
    std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o600))
        .context("failed to restrict the node key")
}

/// A certificate for the request, signed by the CA. Only the public key is
/// taken from the request: what the certificate may do is in `ext`.
fn sign_request(
    csr: &Path,
    ext: &Path,
    ca: &Path,
    ca_key: &Path,
    out: &Path,
    days: u32,
) -> Result<()> {
    openssl(&[
        "x509",
        "-req",
        "-in",
        &csr.to_string_lossy(),
        "-CA",
        &ca.to_string_lossy(),
        "-CAkey",
        &ca_key.to_string_lossy(),
        "-CAcreateserial",
        "-out",
        &out.to_string_lossy(),
        "-days",
        &days.to_string(),
        "-extfile",
        &ext.to_string_lossy(),
    ])
    .map(drop)
}

/// The x509v3 extension file for a node certificate. A node is a server to
/// the nodes that connect to it and a client to the ones it connects to.
fn extensions(hostnames: &[String]) -> String {
    let mut names: Vec<String> = hostnames.iter().map(|h| format!("DNS:{h}")).collect();
    names.push("IP:127.0.0.1".to_string());
    names.push("IP:::1".to_string());
    format!(
        "basicConstraints=CA:FALSE\n\
         keyUsage=critical,digitalSignature\n\
         extendedKeyUsage=serverAuth,clientAuth\n\
         subjectAltName={}\n",
        names.join(",")
    )
}

/// What `openssl <args>` printed.
fn openssl(args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("openssl")
        .args(args)
        .output()
        .context("failed to run openssl")?;
    if !output.status.success() {
        bail!(
            "openssl {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

/// What a node shows the first one to have a certificate signed: a digest of
/// the password every node of one cluster holds. Whoever has that password
/// is a superuser of the cluster already. The password itself is never sent
/// to the health port, and it reaches `openssl` on its input, not on its
/// command line.
pub fn signing_token(password: &str) -> Result<String> {
    let mut child = Command::new("openssl")
        .args(["dgst", "-sha256", "-r"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to run openssl")?;
    child
        .stdin
        .take()
        .context("openssl took no input")?
        .write_all(format!("railway-elasticsearch-ca:{password}").as_bytes())
        .context("failed to write to openssl")?;
    let output = child.wait_with_output().context("openssl did not finish")?;
    let digest = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string();
    if !output.status.success() || digest.len() != 64 {
        bail!("openssl dgst failed");
    }
    Ok(digest)
}

/// A request to sign, as a node sends it to the first one.
#[derive(Debug, Serialize, Deserialize)]
pub struct SignRequest {
    /// PEM. Only its public key is used.
    pub csr: String,
    /// What the certificate is for; loopback is always added.
    pub hostnames: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Signed {
    pub certificate: String,
    pub ca: String,
    pub days: u32,
}

/// Why a request was not signed: the caller's doing, or this node's.
#[derive(Debug)]
pub enum SignError {
    Refused(&'static str),
    Failed(anyhow::Error),
}

/// The first node of a cluster, as the others see it: it signs their
/// certificates with the CA on its volume.
pub struct Signer {
    dir: PathBuf,
    cert_days: u32,
    token: String,
    /// `openssl` keeps the next serial number in a file next to the CA.
    one_at_a_time: Mutex<()>,
    requests: AtomicU64,
}

impl Signer {
    pub fn new(dir: &Path, cert_days: u32, token: String) -> Self {
        Self {
            dir: dir.to_path_buf(),
            cert_days,
            token,
            one_at_a_time: Mutex::new(()),
            requests: AtomicU64::new(0),
        }
    }

    /// Whether an `Authorization` header carries this cluster's token.
    pub fn authorized(&self, header: Option<&str>) -> bool {
        header
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|shown| same(shown.as_bytes(), self.token.as_bytes()))
    }

    pub fn sign(&self, request: &SignRequest) -> std::result::Result<Signed, SignError> {
        check_request(request).map_err(SignError::Refused)?;
        let _guard = self.one_at_a_time.lock().unwrap_or_else(|e| e.into_inner());
        let n = self.requests.fetch_add(1, Ordering::Relaxed);
        let scratch = |ext: &str| self.dir.join(format!("sign-{n}.{ext}"));
        let (csr, ext, out) = (scratch("csr"), scratch("ext"), scratch("crt"));
        let files = TlsFiles::in_dir(&self.dir);
        let signed = (|| {
            std::fs::write(&csr, &request.csr).context("failed to write the request")?;
            std::fs::write(&ext, extensions(&request.hostnames))
                .context("failed to write the extension file")?;
            sign_request(
                &csr,
                &ext,
                &files.ca,
                &self.dir.join("ca.key"),
                &out,
                self.cert_days,
            )?;
            Ok(Signed {
                certificate: std::fs::read_to_string(&out)
                    .context("failed to read the signed certificate")?,
                ca: std::fs::read_to_string(&files.ca).context("failed to read the CA")?,
                days: self.cert_days,
            })
        })();
        for path in [&csr, &ext, &out] {
            let _ = std::fs::remove_file(path);
        }
        if signed.is_ok() {
            info!(hostnames = ?request.hostnames, "signed a node's certificate");
        }
        signed.map_err(SignError::Failed)
    }
}

/// Both end up in files `openssl` reads: a request that is one PEM block of
/// a sane size, and names that are hostnames.
fn check_request(request: &SignRequest) -> std::result::Result<(), &'static str> {
    let csr = request.csr.trim();
    if csr.len() > MAX_CSR_BYTES
        || !csr.starts_with("-----BEGIN CERTIFICATE REQUEST-----")
        || !csr.ends_with("-----END CERTIFICATE REQUEST-----")
        || csr.matches("-----BEGIN").count() != 1
    {
        return Err("csr must be one PEM certificate request");
    }
    if request.hostnames.is_empty()
        || request.hostnames.len() > MAX_HOSTNAMES
        || !request.hostnames.iter().all(|h| is_hostname(h))
    {
        return Err("hostnames must be a short list of hostnames");
    }
    Ok(())
}

/// Equal, in time that depends on the lengths alone.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issued(hostnames: &[&str], not_after_unix: u64) -> Issued {
        Issued {
            hostnames: hostnames.iter().map(|h| h.to_string()).collect(),
            not_after_unix,
        }
    }

    #[test]
    fn a_certificate_is_reissued_when_missing_near_expiry_or_for_other_hostnames() {
        let now = 1_000_000_000;
        let far = now + 400 * 24 * 60 * 60;
        let names = vec!["es-1.railway.internal".to_string()];
        assert!(needs_reissue(None, &names, now));
        assert!(!needs_reissue(
            Some(&issued(&["es-1.railway.internal"], far)),
            &names,
            now
        ));
        assert!(needs_reissue(
            Some(&issued(&["es-1.railway.internal"], now + 60)),
            &names,
            now
        ));
        assert!(needs_reissue(
            Some(&issued(&["other.railway.internal"], far)),
            &names,
            now
        ));
    }

    #[test]
    fn a_node_certificate_is_for_both_ends_of_a_connection() {
        let ext = extensions(&["es-2.railway.internal".to_string()]);
        assert!(ext.contains("extendedKeyUsage=serverAuth,clientAuth"));
        assert!(ext.contains("subjectAltName=DNS:es-2.railway.internal,IP:127.0.0.1,IP:::1"));
        assert!(ext.contains("basicConstraints=CA:FALSE"));
    }

    fn request(csr: &str, hostnames: &[&str]) -> SignRequest {
        SignRequest {
            csr: csr.to_string(),
            hostnames: hostnames.iter().map(|h| h.to_string()).collect(),
        }
    }

    const CSR: &str =
        "-----BEGIN CERTIFICATE REQUEST-----\nMIIB\n-----END CERTIFICATE REQUEST-----\n";

    #[test]
    fn only_one_request_for_hostnames_is_signed() {
        assert!(check_request(&request(CSR, &["es-2.railway.internal"])).is_ok());
        assert!(check_request(&request("not pem", &["es-2.railway.internal"])).is_err());
        assert!(
            check_request(&request(&format!("{CSR}{CSR}"), &["es-2.railway.internal"])).is_err()
        );
        assert!(check_request(&request(CSR, &[])).is_err());
        assert!(check_request(&request(CSR, &["a b"])).is_err());
        assert!(check_request(&request(CSR, &["x\nsubjectAltName=DNS:evil"])).is_err());
    }

    #[test]
    fn the_token_must_be_shown_whole() {
        let signer = Signer::new(Path::new("/nowhere"), 820, "token".into());
        assert!(signer.authorized(Some("Bearer token")));
        assert!(!signer.authorized(Some("Bearer toke")));
        assert!(!signer.authorized(Some("token")));
        assert!(!signer.authorized(None));
    }

    #[test]
    fn the_installed_copy_is_the_three_files_the_server_reads() {
        let volume = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let files = TlsFiles::in_dir(volume.path());
        for (path, body) in [
            (&files.ca, "ca"),
            (&files.cert, "cert"),
            (&files.key, "key"),
        ] {
            std::fs::write(path, body).unwrap();
        }
        std::fs::write(volume.path().join("ca.key"), "secret").unwrap();
        install(&files, config.path(), None).unwrap();
        let installed = config.path().join(INSTALLED_DIR);
        assert_eq!(
            std::fs::read_to_string(installed.join("node.key")).unwrap(),
            "key"
        );
        assert_eq!(
            std::fs::read_to_string(installed.join("ca.crt")).unwrap(),
            "ca"
        );
        assert!(!installed.join("ca.key").exists());
        let mode = std::fs::metadata(installed.join("node.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
