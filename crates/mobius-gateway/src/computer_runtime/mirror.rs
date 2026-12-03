//! Serve the two managed installers through the same Rust HTTPS client as the Node distribution.
use super::{ComputerConfig, Error, Result};
use futures_util::TryStreamExt as _;
use http_body_util::{Either, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::CONTENT_LENGTH;
use hyper::{Method, Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use url::Url;

const MAX_CONNECTIONS: usize = 8;
const HEADER_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) struct Mirror {
    connection_timeout: Duration,
    listener: TcpListener,
    prefix: String,
    npm: bool,
    registry: Url,
    browsers: Url,
    chromium: Url,
    client: mobius::backend::model::provider::HttpClient,
}

fn source(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|error| Error::Invalid(error.to_string()))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Invalid(
            "installer source must be an HTTPS base URL without credentials, query or fragment"
                .into(),
        ));
    }
    Ok(url)
}

impl Mirror {
    pub(super) async fn open(config: &ComputerConfig, npm: bool) -> Result<Self> {
        let registry = std::env::var("npm_config_registry")
            .unwrap_or_else(|_| "https://registry.npmjs.org".into());
        let browsers = std::env::var("PLAYWRIGHT_DOWNLOAD_HOST")
            .unwrap_or_else(|_| "https://cdn.playwright.dev".into());
        let chromium = std::env::var("PLAYWRIGHT_CHROMIUM_DOWNLOAD_HOST").ok();
        let ca = npm
            .then(|| {
                std::env::var_os("npm_config_cafile")
                    .or_else(|| std::env::var_os("NPM_CONFIG_CAFILE"))
            })
            .flatten()
            .or_else(|| std::env::var_os("NODE_EXTRA_CA_CERTS"))
            .map(PathBuf::from);
        let registry = source(&registry)?;
        let client = super::download_client(
            config,
            config.ca_file.as_deref().or(ca.as_deref()),
            npm.then_some(&registry),
        )?;
        Ok(Self {
            connection_timeout: HEADER_TIMEOUT
                + Duration::from_secs(config.download_timeout_seconds),
            listener: TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?,
            prefix: format!("/{}/", uuid::Uuid::new_v4()),
            npm,
            registry,
            chromium: source(chromium.as_deref().unwrap_or(&browsers))?,
            browsers: source(&browsers)?,
            client,
        })
    }

    fn upstream(&self, path: &str) -> Result<Url> {
        let invalid = || Error::Invalid("unrecognized installer artifact".into());
        let (role, artifact) = path
            .strip_prefix(&self.prefix)
            .and_then(|s| s.split_once('/'))
            .ok_or_else(invalid)?;
        if artifact.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        }) {
            return Err(invalid());
        }
        let origin = match role {
            "npm"
                if self.npm
                    && super::LOCKFILE
                        .contains(&format!("\"https://registry.npmjs.org/{artifact}\"")) =>
            {
                &self.registry
            }
            "browser" | "chromium"
                if !self.npm
                    && artifact.starts_with("builds/")
                    && Path::new(artifact)
                        .extension()
                        .is_some_and(|ext| ext == "zip") =>
            {
                if role == "chromium" {
                    &self.chromium
                } else {
                    &self.browsers
                }
            }
            _ => return Err(invalid()),
        };
        Url::parse(&format!(
            "{}/{artifact}",
            origin.as_str().trim_end_matches('/')
        ))
        .map_err(|error| Error::Invalid(error.to_string()))
    }

    pub(super) fn configure(&self, command: &mut Command, directory: &Path) -> Result<()> {
        let address = self.listener.local_addr()?;
        let base = format!("http://{address}{}", self.prefix);
        if self.npm {
            // npm's registry replacement drops path prefixes. Pin the two tarball URLs
            // to this mirror and preserve all integrity hashes from the shipping lock.
            let lockfile = directory.join("package-lock.json");
            let contents = std::fs::read_to_string(&lockfile)?;
            std::fs::write(
                lockfile,
                contents.replace("https://registry.npmjs.org/", &format!("{base}npm/")),
            )?;
            command
                .env("npm_config_replace_registry_host", "never")
                .env("npm_config_update_notifier", "false");
        }
        let guard = directory.join(".installer-network.cjs");
        let guard = guard
            .to_str()
            .ok_or_else(|| Error::Invalid("Node installer path must be UTF-8".into()))?;
        command
            .env(
                "NODE_OPTIONS",
                format!("--require={}", serde_json::to_string(guard)?),
            )
            .env("MOBIUS_INSTALLER_PORT", address.port().to_string())
            .env("npm_config_registry", format!("{base}npm/"))
            .env("PLAYWRIGHT_DOWNLOAD_HOST", format!("{base}browser"))
            .env(
                "PLAYWRIGHT_CHROMIUM_DOWNLOAD_HOST",
                format!("{base}chromium"),
            );
        Ok(())
    }

    pub(super) async fn serve(&self) -> Result<()> {
        let incoming = futures_util::stream::try_unfold(&self.listener, |listener| async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => return Ok(Some((stream, listener))),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => return Err(error),
                }
            }
        });
        incoming
            .try_for_each_concurrent(MAX_CONNECTIONS, |stream| async move {
                self.serve_connection(stream).await;
                Ok(())
            })
            .await?;
        Ok(())
    }

    async fn serve_connection(&self, stream: TcpStream) {
        let service = hyper::service::service_fn(|request: Request<Incoming>| async move {
            let target = self
                .upstream(request.uri().path())
                .ok()
                .filter(|_| request.method() == Method::GET && request.uri().query().is_none());
            let Some(url) = target else {
                return Response::builder()
                    .status(404)
                    .body(Either::Left(Full::new(Bytes::new())));
            };
            let response = match self.client.get(url).send().await {
                Ok(response) => response,
                Err(error) => {
                    tracing::debug!(error = %error.without_url(), "installer HTTPS download failed");
                    return Response::builder().status(502).body(Either::Left(Full::new(
                        Bytes::from_static(b"Installer HTTPS download failed"),
                    )));
                }
            };
            let mut builder = Response::builder().status(response.status());
            if !response.status().is_success() {
                return builder.body(Either::Left(Full::new(Bytes::new())));
            }
            if let Some(size) = response.content_length() {
                builder = builder.header(CONTENT_LENGTH, size);
            }
            builder.body(Either::Right(StreamBody::new(
                response.bytes_stream().map_ok(Frame::data),
            )))
        });
        // Bound a slow reader even after its upstream response is ready. Dropping
        // the mirror cancels these connection futures together with the installer.
        let connection = hyper::server::conn::http1::Builder::new()
            .keep_alive(false)
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT)
            .serve_connection(TokioIo::new(stream), service);
        if let Ok(Err(error)) = tokio::time::timeout(self.connection_timeout, connection).await {
            tracing::debug!(%error, "installer client connection ended");
        }
    }
}

#[cfg(test)]
mod tests;
