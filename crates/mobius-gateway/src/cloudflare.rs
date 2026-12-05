//! Lifecycle for one Cloudflare Tunnel connector.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use url::Url;

use crate::client::Endpoint;
use crate::config::{CloudflareConfig, ConfigStore, GatewayConfig, load_secret_file};
use crate::{Error, Result};

/// How long a pairing waits for a Quick Tunnel's address; local serving never waits.
pub(crate) const PUBLIC_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct CloudflareTunnel {
    child: Child,
    endpoint: Option<Endpoint>,
    quick_endpoint: Option<oneshot::Receiver<Result<Endpoint>>>,
}

impl CloudflareTunnel {
    pub(crate) fn start(store: &ConfigStore, config: &GatewayConfig) -> Result<Option<Self>> {
        let Some(cloudflare) = &config.cloudflare else {
            return Ok(None);
        };
        let mut command = match cloudflare {
            CloudflareConfig::Quick => {
                quick_tunnel_command(cloudflared_executable(), config.listen)
            }
            CloudflareConfig::Named { .. } => {
                let token_path = store.cloudflare_token_path();
                load_secret_file(&token_path)?;
                named_tunnel_command(cloudflared_executable(), &token_path)
            }
        };
        command.kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            Error::Invalid(format!(
                "failed to start bundled cloudflared; install it beside mobius-gateway or on PATH: {error}"
            ))
        })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::Internal("failed to capture cloudflared output".into()))?;
        let (endpoint, quick_endpoint) = match cloudflare {
            CloudflareConfig::Quick => {
                let (sender, receiver) = oneshot::channel();
                tokio::spawn(drain_quick_stderr(stderr, sender));
                (None, Some(receiver))
            }
            CloudflareConfig::Named { .. } => {
                tokio::spawn(drain_stderr(stderr));
                let endpoint = cloudflare
                    .endpoint()
                    .ok_or_else(|| Error::Internal("named Cloudflare endpoint is missing".into()))?
                    .parse()?;
                (Some(endpoint), None)
            }
        };
        Ok(Some(Self {
            child,
            endpoint,
            quick_endpoint,
        }))
    }

    /// Hands over the public endpoint once the tunnel has one, however long that takes.
    pub(crate) async fn endpoint(&mut self) -> Result<Endpoint> {
        if let Some(status) = self.child.try_wait()? {
            return Err(Error::Internal(format!(
                "cloudflared stopped during startup with {status}"
            )));
        }
        if let Some(endpoint) = self.endpoint.take() {
            return Ok(endpoint);
        }
        let receiver = self.quick_endpoint.take().ok_or_else(|| {
            Error::Internal("Cloudflare Quick Tunnel address is no longer available".into())
        })?;
        let endpoint = receiver.await.map_err(|error| {
            Error::Internal(format!(
                "cloudflared stopped before assigning an address: {error}"
            ))
        })??;
        if let Some(status) = self.child.try_wait()? {
            return Err(Error::Internal(format!(
                "cloudflared stopped during startup with {status}"
            )));
        }
        Ok(endpoint)
    }

    pub(crate) async fn wait(&mut self) -> Result<()> {
        let status = self.child.wait().await?;
        Err(Error::Internal(format!(
            "cloudflared stopped unexpectedly with {status}"
        )))
    }
}

async fn drain_quick_stderr(
    stderr: impl AsyncRead + Unpin,
    sender: oneshot::Sender<Result<Endpoint>>,
) {
    let mut lines = BufReader::new(stderr).lines();
    let mut sender = Some(sender);
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if let Some(endpoint) = line.split_ascii_whitespace().find_map(quick_endpoint)
                    && let Some(sender) = sender.take()
                {
                    report_quick_endpoint(sender, Ok(endpoint));
                }
            }
            Ok(None) => break,
            Err(error) => {
                if let Some(sender) = sender.take() {
                    report_quick_endpoint(sender, Err(error.into()));
                }
                return;
            }
        }
    }
    if let Some(sender) = sender {
        report_quick_endpoint(
            sender,
            Err(Error::Internal(
                "cloudflared stopped before assigning an address".into(),
            )),
        );
    }
}

fn report_quick_endpoint(sender: oneshot::Sender<Result<Endpoint>>, endpoint: Result<Endpoint>) {
    if sender.send(endpoint).is_err() {
        tracing::debug!("Cloudflare Quick Tunnel startup stopped waiting for its address");
    }
}

async fn drain_stderr(mut stderr: impl AsyncRead + Unpin) {
    if let Err(error) = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await {
        tracing::debug!(%error, "cloudflared output stopped");
    }
}

pub(crate) fn quick_hostname(host: &str) -> bool {
    host.strip_suffix('.')
        .unwrap_or(host)
        .split_once('.')
        .is_some_and(|(label, domain)| {
            domain.eq_ignore_ascii_case("trycloudflare.com") && crate::hostnames::valid_label(label)
        })
}

fn quick_endpoint(candidate: &str) -> Option<Endpoint> {
    let url = Url::parse(candidate).ok()?;
    let hostname = url.host_str()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
        || !quick_hostname(hostname)
        || (candidate != format!("https://{hostname}")
            && candidate != format!("https://{hostname}/"))
    {
        return None;
    }
    format!("wss://{hostname}").parse().ok()
}

fn tunnel_command(program: impl Into<OsString>) -> Command {
    let mut command = Command::new(program.into());
    command
        .args(["tunnel", "--no-autoupdate"])
        .env_remove("TUNNEL_TOKEN")
        .env_remove("TUNNEL_TOKEN_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn quick_tunnel_command(program: impl Into<OsString>, listen: SocketAddr) -> Command {
    let mut command = tunnel_command(program);
    command
        .arg("--config")
        .arg(empty_config_path())
        .arg("--url")
        .arg(format!("http://{listen}"));
    command
}

fn named_tunnel_command(program: impl Into<OsString>, token_path: &Path) -> Command {
    let mut command = tunnel_command(program);
    command.arg("run").arg("--token-file").arg(token_path);
    command
}

fn empty_config_path() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn cloudflared_executable() -> OsString {
    let name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join(name)))
        .filter(|path| path.is_file())
        .map_or_else(|| OsString::from(name), PathBuf::into_os_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;

    #[test]
    fn quick_endpoint_rejects_untrusted_url_shapes() {
        assert!(quick_hostname("bright-river.TRYCLOUDFLARE.COM."));
        for candidate in [
            "http://bright-river.trycloudflare.com",
            "https://eviltrycloudflare.com",
            "https://user@bright-river.trycloudflare.com",
            "https://bright-river.trycloudflare.com:8443",
            "https://bright-river.trycloudflare.com?query",
            "https://bright-river.trycloudflare.com#fragment",
        ] {
            assert!(quick_endpoint(candidate).is_none(), "accepted {candidate}");
        }
    }

    #[tokio::test]
    async fn quick_stderr_keeps_draining_after_discovery() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let (sender, receiver) = oneshot::channel();
        let draining = tokio::spawn(drain_quick_stderr(reader, sender));
        writer
            .write_all(b"https://bright-river.trycloudflare.com\n")
            .await
            .expect("write endpoint");
        let endpoint = receiver.await.expect("endpoint sender").expect("endpoint");
        writer
            .write_all(&vec![b'x'; 1024])
            .await
            .expect("stderr remains drained");
        drop(writer);
        tokio::time::timeout(Duration::from_secs(1), draining)
            .await
            .expect("drainer completes")
            .expect("drainer task");

        assert_eq!(endpoint.to_string(), "wss://bright-river.trycloudflare.com");
    }

    #[test]
    fn named_tunnel_command_passes_only_the_token_file_path() {
        let command = named_tunnel_command("cloudflared", Path::new("/private/cloudflare-token"));
        let arguments = command
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            arguments,
            [
                "tunnel",
                "--no-autoupdate",
                "run",
                "--token-file",
                "/private/cloudflare-token"
            ]
        );
    }
}
