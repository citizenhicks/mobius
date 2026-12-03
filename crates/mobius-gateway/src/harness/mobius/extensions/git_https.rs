//! Give Git smart HTTP over the same authenticated TLS connector as other outbound clients.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use futures_util::TryStreamExt as _;
use http_body_util::{Either, Empty};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    AUTHORIZATION, CONNECTION, COOKIE, HOST, HeaderValue, LOCATION, PROXY_AUTHORIZATION, SET_COOKIE,
};
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use mobius::protocol::tls::external::{Compatibility, connect_tls, is_clean_https_url};
use percent_encoding::percent_decode_str;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use url::{Position, Url};

use crate::{Error, Result};

const DISCOVERY: &str = "info/refs?service=git-upload-pack";
const MAX_CONNECTIONS: usize = 8;
const MAX_REDIRECTS: usize = 5;
const HEADER_TIMEOUT: Duration = Duration::from_secs(3);

/// Aborts upstream HTTP/1.1 connection drivers when the local proxy connection ends.
struct UpstreamTasks(Mutex<Vec<JoinHandle<()>>>);

impl UpstreamTasks {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn track(&self, handle: JoinHandle<()>) {
        if let Ok(mut tasks) = self.0.lock() {
            tasks.push(handle);
        } else {
            handle.abort();
        }
    }
}

impl Drop for UpstreamTasks {
    fn drop(&mut self) {
        if let Ok(tasks) = self.0.get_mut() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
    }
}

pub(super) fn take_authorization(url: &mut Url) -> Result<Option<HeaderValue>> {
    if url.username().is_empty() && url.password().is_none() {
        return Ok(None);
    }
    let mut credentials: Vec<u8> = percent_decode_str(url.username()).collect();
    if credentials.contains(&b':') {
        return Err(Error::Invalid(
            "a Git HTTP username cannot contain a colon".into(),
        ));
    }
    credentials.push(b':');
    credentials.extend(percent_decode_str(url.password().unwrap_or_default()));
    if credentials.iter().any(u8::is_ascii_control) {
        return Err(Error::Invalid(
            "invalid control character in Git credentials".into(),
        ));
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
    let mut header = HeaderValue::from_str(&format!("Basic {encoded}"))
        .map_err(|error| Error::Invalid(format!("invalid Git authorization header: {error}")))?;
    header.set_sensitive(true);
    url.set_password(None)
        .and_then(|()| url.set_username(""))
        .map_err(|()| Error::Invalid("invalid Git URL".into()))?;
    Ok(Some(header))
}

pub(super) async fn serve(
    listener: TcpListener,
    authority: &str,
    origin: &Url,
    authorization: Option<&HeaderValue>,
) -> Error {
    // Git sees only synthetic repository IDs. Each discovery redirect authorizes one
    // new repository and each subsequent request opens its own verified TLS connection.
    let repositories = Mutex::new(vec![Arc::new(origin.to_owned())]);
    let incoming = futures_util::stream::try_unfold(&listener, |listener| async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => return Ok(Some((stream, listener))),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(Error::from(error)),
            }
        }
    });
    match incoming
        .try_for_each_concurrent(MAX_CONNECTIONS, |local| {
            serve_connection(local, authority, origin, authorization, &repositories)
        })
        .await
    {
        Ok(()) => Error::Internal("extension HTTPS proxy stopped unexpectedly".into()),
        Err(error) => error,
    }
}

async fn serve_connection(
    local: TcpStream,
    authority: &str,
    origin: &Url,
    authorization: Option<&HeaderValue>,
    repositories: &Mutex<Vec<Arc<Url>>>,
) -> Result<()> {
    let upstream_tasks = UpstreamTasks::new();
    let service = service_fn(|mut request: Request<Incoming>| {
        let upstream_tasks = &upstream_tasks;
        async move {
            if request
                .uri()
                .authority()
                .map(hyper::http::uri::Authority::as_str)
                != Some(authority)
            {
                let empty: Either<Empty<Bytes>, Incoming> = Either::Left(Empty::new());
                return Response::builder()
                    .status(404)
                    .body(empty)
                    .map_err(io::Error::other);
            }
            let path = request.uri().path_and_query().ok_or_else(invalid_request)?;
            let (index, command) = path
                .as_str()
                .strip_prefix('/')
                .and_then(|p| p.split_once('/'))
                .ok_or_else(invalid_request)?;
            let discovery = request.method() == Method::GET && command == DISCOVERY;
            if !(discovery || (request.method() == Method::POST && command == "git-upload-pack")) {
                return Err(invalid_request());
            }
            let index: usize = index.parse().map_err(|_invalid| invalid_request())?;
            let repository = {
                let table = repositories.lock().map_err(|error| {
                    io::Error::other(crate::poisoned("extension redirect table")(error))
                })?;
                table
                    .get(index)
                    .map(Arc::clone)
                    .ok_or_else(invalid_request)?
            };
            let target = Url::parse(&format!(
                "{}/{command}",
                repository.as_str().trim_end_matches('/')
            ))
            .map_err(io::Error::other)?;
            let uri: Uri = target[Position::BeforePath..]
                .parse()
                .map_err(io::Error::other)?;
            *request.uri_mut() = uri;
            upstream_headers(request.headers_mut(), origin, &repository, authorization)?;
            let host = repository
                .host_str()
                .ok_or_else(invalid_request)?
                .trim_matches(['[', ']']);
            let port = repository.port().unwrap_or(443);
            let compatibility = if github_git_origin(host, port) {
                Compatibility::ConventionalPublic
            } else {
                Compatibility::PostQuantum
            };
            let remote = connect_tls(host, port, compatibility).await?;
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(remote))
                    .await
                    .map_err(io::Error::other)?;
            upstream_tasks.track(tokio::spawn(async move {
                if let Ok(Err(error)) = tokio::time::timeout(super::GIT_TIMEOUT, connection).await {
                    tracing::debug!(%error, "extension upstream HTTPS connection ended");
                }
            }));
            let mut response = sender
                .send_request(request)
                .await
                .map_err(io::Error::other)?;
            response.headers_mut().remove(SET_COOKIE);
            if response.status().is_redirection() {
                if !discovery {
                    return Err(invalid_request());
                }
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(invalid_request)?;
                let destination = discovery_redirect(&target, location)?;
                let mut table = repositories.lock().map_err(|error| {
                    io::Error::other(crate::poisoned("extension redirect table")(error))
                })?;
                if table.len() > MAX_REDIRECTS
                    || table
                        .iter()
                        .any(|existing| existing.as_ref() == &destination)
                {
                    return Err(invalid_request());
                }
                let local = format!("http://{authority}/{}/{DISCOVERY}", table.len());
                table.push(Arc::new(destination));
                drop(table);
                response.headers_mut().insert(
                    LOCATION,
                    HeaderValue::from_str(&local).map_err(io::Error::other)?,
                );
            }
            Ok(response.map(Either::Right))
        }
    });
    let connection = hyper::server::conn::http1::Builder::new()
        .keep_alive(false)
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .serve_connection(TokioIo::new(local), service);
    match tokio::time::timeout(super::GIT_TIMEOUT, connection).await {
        Ok(Err(error)) if error.is_user() => {
            let cause = std::error::Error::source(&error)
                .map_or_else(|| error.to_string(), ToString::to_string);
            Err(Error::Invalid(format!(
                "extension HTTPS transport failed: {cause}"
            )))
        }
        Ok(Err(error)) => {
            tracing::debug!(%error, "extension proxy connection ended");
            Ok(())
        }
        Err(_elapsed) => {
            tracing::debug!("extension proxy connection timed out");
            Ok(())
        }
        Ok(Ok(())) => Ok(()),
    }
}

fn github_git_origin(host: &str, port: u16) -> bool {
    port == 443 && host.eq_ignore_ascii_case("github.com")
}

fn upstream_headers(
    headers: &mut HeaderMap,
    origin: &Url,
    repository: &Url,
    authorization: Option<&HeaderValue>,
) -> io::Result<()> {
    headers.insert(
        HOST,
        HeaderValue::from_str(&repository[Position::BeforeHost..Position::AfterPort])
            .map_err(io::Error::other)?,
    );
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    headers.remove("proxy-connection");
    headers.remove(PROXY_AUTHORIZATION);
    // All upstreams share a synthetic Git URL. A cookie jar cannot scope their credentials.
    headers.remove(COOKIE);
    headers.remove(AUTHORIZATION);
    if let Some(header) = authorization.filter(|_| repository.origin() == origin.origin()) {
        headers.insert(AUTHORIZATION, header.clone()); // rules-allow: the request owns its credential header
    }
    Ok(())
}

fn discovery_redirect(current: &Url, location: &str) -> io::Result<Url> {
    let mut next = current
        .join(location)
        .map_err(|_invalid| invalid_request())?;
    if next.query() != Some("service=git-upload-pack") {
        return Err(invalid_request());
    }
    next.set_query(None);
    if !is_clean_https_url(&next) {
        return Err(invalid_request());
    }
    let base = next
        .path()
        .strip_suffix("/info/refs")
        .ok_or_else(invalid_request)?
        .to_owned();
    next.set_path(&base);
    Ok(next)
}

fn invalid_request() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a smart HTTP request for this Git repository",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_git_exception_requires_the_canonical_https_origin() {
        assert!(
            github_git_origin("GitHub.com", 443),
            "canonical github.com:443 must qualify for the GitHub compatibility exception"
        );
        for (host, port) in [
            ("github.com", 8443),
            ("codeberg.org", 443),
            ("gist.github.com", 443),
            ("github.com.example", 443),
        ] {
            assert!(
                !github_git_origin(host, port),
                "{host}:{port} must not qualify for the GitHub compatibility exception"
            );
        }
    }

    #[tokio::test]
    async fn unrelated_requests_leave_the_clone_proxy_available() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = tokio::spawn(async move {
            let origin = Url::parse("https://git.example/repo").unwrap();
            serve(listener, "secret.invalid", &origin, None).await
        });
        for _ in 0..2 {
            let mut peer = TcpStream::connect(address).await.unwrap();
            peer.write_all(b"GET http://other.invalid/0/info/refs?service=git-upload-pack HTTP/1.1\r\nHost: other.invalid\r\n\r\n").await.unwrap();
            let mut response = String::new();
            peer.read_to_string(&mut response).await.unwrap();
            assert!(
                response.starts_with("HTTP/1.1 404"),
                "unexpected response to unrelated host: {response}"
            );
        }
        serving.abort();
    }

    #[test]
    fn github_discovery_redirects_scope_private_credentials() {
        let github = Url::parse("https://github.com/owner/private.git").unwrap();
        let current =
            Url::parse("https://github.com/owner/private.git/info/refs?service=git-upload-pack")
                .unwrap();
        let private = HeaderValue::from_static("Basic test");
        for (location, same_origin) in [
            ("/renamed/repo/info/refs?service=git-upload-pack", true),
            (
                "https://github.com:443/alias/info/refs?service=git-upload-pack",
                true,
            ),
            (
                "https://github.com:444/alias/info/refs?service=git-upload-pack",
                false,
            ),
            (
                "https://api.github.com/alias/info/refs?service=git-upload-pack",
                false,
            ),
            (
                "https://github.com.example/alias/info/refs?service=git-upload-pack",
                false,
            ),
        ] {
            let destination = discovery_redirect(&current, location).unwrap();
            for credential in [None, Some(&private)] {
                let mut headers = HeaderMap::new();
                headers.insert(AUTHORIZATION, HeaderValue::from_static("local-only"));
                headers.insert(PROXY_AUTHORIZATION, HeaderValue::from_static("proxy-only"));
                headers.insert(COOKIE, HeaderValue::from_static("session=local"));
                upstream_headers(&mut headers, &github, &destination, credential).unwrap();
                assert_eq!(
                    headers.get(AUTHORIZATION),
                    credential.filter(|_| same_origin)
                );
                assert!(
                    headers.get(PROXY_AUTHORIZATION).is_none(),
                    "proxy authorization must be stripped"
                );
                assert!(
                    headers.get(COOKIE).is_none(),
                    "cookies must be stripped from upstream Git requests"
                );
            }
        }
    }

    #[test]
    fn only_https_smart_discovery_redirects_are_authorized() {
        let current =
            Url::parse("https://git.example/old/info/refs?service=git-upload-pack").unwrap();
        let next = discovery_redirect(&current, "/new/info/refs?service=git-upload-pack").unwrap();
        assert_eq!(next.as_str(), "https://git.example/new");
        for location in [
            "http://git.example/new/info/refs?service=git-upload-pack",
            "https://name:secret@git.example/new/info/refs?service=git-upload-pack",
            "/collector?service=git-upload-pack",
            "/new/info/refs?service=git-receive-pack",
        ] {
            assert!(
                discovery_redirect(&current, location).is_err(),
                "redirect {location} must be rejected"
            );
        }
    }
}
