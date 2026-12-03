//! Serve the two managed installers through the same Rust HTTPS client as the Node distribution.
use super::{ComputerConfig, Error, Result};
use futures_util::TryStreamExt as _;
use http_body_util::{Either, Empty, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::CONTENT_LENGTH;
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use tokio::net::TcpListener;
use tokio::process::Command;
use url::Url;

pub(super) struct Mirror {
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
        Ok(Self {
            listener: TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?,
            prefix: format!("/{}/", uuid::Uuid::new_v4()),
            npm,
            registry: source(&registry)?,
            chromium: source(chromium.as_deref().unwrap_or(&browsers))?,
            browsers: source(&browsers)?,
            client: super::download_client(config, config.ca_file.as_deref().or(ca.as_deref()))?,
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
        loop {
            let (stream, _) = self.listener.accept().await?;
            let service = hyper::service::service_fn(|request: Request<Incoming>| async move {
                let target = self
                    .upstream(request.uri().path())
                    .ok()
                    .filter(|_| request.method() == Method::GET && request.uri().query().is_none());
                let Some(url) = target else {
                    return Response::builder()
                        .status(404)
                        .body(Either::Left(Empty::<Bytes>::new()))
                        .map_err(|error| Error::Internal(error.to_string()));
                };
                let response = self
                    .client
                    .get(url)
                    .send()
                    .await
                    .and_then(mobius::backend::model::provider::HttpResponse::error_for_status)
                    .map_err(|e| {
                        Error::Invalid(format!(
                            "installer HTTPS download failed: {}",
                            e.without_url()
                        ))
                    })?;
                let mut builder = Response::builder().status(response.status());
                if let Some(size) = response.content_length() {
                    builder = builder.header(CONTENT_LENGTH, size);
                }
                builder
                    .body(Either::Right(StreamBody::new(
                        response.bytes_stream().map_ok(Frame::data),
                    )))
                    .map_err(|error| Error::Internal(error.to_string()))
            });
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await
                .map_err(|error| {
                    let cause = std::error::Error::source(&error)
                        .map_or_else(|| error.to_string(), ToString::to_string);
                    Error::Invalid(format!("installer download failed: {cause}"))
                })?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn each_installer_can_read_only_its_approved_artifacts() {
        let mut mirror = Mirror::open(&ComputerConfig::default(), true)
            .await
            .unwrap();
        mirror.registry = source("https://mirror.example/packages").unwrap();
        mirror.chromium = source("https://browser.example/downloads").unwrap();
        let url = |artifact: &str| format!("{}{artifact}", mirror.prefix);
        let tarball = url("npm/playwright/-/playwright-1.65.0.tgz");
        let browser = url("chromium/builds/cft/release/chrome.zip");
        assert_eq!(
            mirror.upstream(&tarball).unwrap().as_str(),
            "https://mirror.example/packages/playwright/-/playwright-1.65.0.tgz"
        );
        assert!(mirror.upstream(&browser).is_err());
        assert!(mirror.upstream(&url("npm/unlocked/-/other.tgz")).is_err());
        assert!(
            mirror
                .upstream("/unguessable/npm/playwright/-/playwright-1.65.0.tgz")
                .is_err()
        );
        mirror.npm = false;
        assert_eq!(
            mirror.upstream(&browser).unwrap().as_str(),
            "https://browser.example/downloads/builds/cft/release/chrome.zip"
        );
        assert!(mirror.upstream(&tarball).is_err());
        for path in [
            "chromium/builds/../other.zip",
            "browser/builds/%2e%2e/other.zip",
            "browser/https://elsewhere.example/file.zip",
        ] {
            assert!(mirror.upstream(&url(path)).is_err());
        }
    }
}
