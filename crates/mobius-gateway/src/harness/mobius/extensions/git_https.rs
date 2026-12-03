//! Give system Git smart HTTP over the same authenticated TLS connector as other outbound clients.
use crate::Error;
use hyper::body::Incoming;
use hyper::header::{CONNECTION, HOST, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Uri};
use hyper_util::rt::TokioIo;
use std::io;
use tokio::net::TcpListener;
use url::{Position, Url};

pub(super) async fn serve(listener: TcpListener, authority: &str, origin: &Url) -> Error {
    // Smart HTTP uses sequential discovery and upload-pack requests on a shallow clone.
    loop {
        let result = async {
            let (local, _) = listener.accept().await?;
            let service = service_fn(|mut request: Request<Incoming>| async move {
                let path = request.uri().path_and_query().ok_or_else(invalid_request)?;
                let git_path = path
                    .as_str()
                    .strip_prefix(origin.path().trim_end_matches('/'))
                    .ok_or_else(invalid_request)?;
                if request
                    .uri()
                    .authority()
                    .map(hyper::http::uri::Authority::as_str)
                    != Some(authority)
                    || !matches!(
                        (request.method(), git_path),
                        (&Method::GET, "/info/refs?service=git-upload-pack")
                            | (&Method::POST, "/git-upload-pack")
                    )
                {
                    return Err(invalid_request());
                }
                *request.uri_mut() = Uri::builder()
                    .path_and_query(path.to_owned())
                    .build()
                    .map_err(io::Error::other)?;
                request.headers_mut().insert(
                    HOST,
                    HeaderValue::from_str(&origin[Position::BeforeHost..Position::AfterPort])
                        .map_err(io::Error::other)?,
                );
                request
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                request.headers_mut().remove("proxy-connection");
                let host = origin
                    .host_str()
                    .ok_or_else(invalid_request)?
                    .trim_matches(['[', ']']);
                let remote = mobius::protocol::tls::external::connect_tls(
                    host,
                    origin.port().unwrap_or(443),
                )
                .await?;
                let (mut sender, connection) =
                    hyper::client::conn::http1::handshake(TokioIo::new(remote))
                        .await
                        .map_err(io::Error::other)?;
                // The body streams to Git. Closing the local client drops the response,
                // and the deadline bounds a stalled upstream connection.
                tokio::spawn(tokio::time::timeout(super::GIT_TIMEOUT, connection));
                sender.send_request(request).await.map_err(io::Error::other)
            });
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(local), service)
                .await
                .map_err(|error| {
                    Error::Invalid(format!("extension HTTPS transport failed: {error}"))
                })
        }
        .await;
        if let Err(error) = result {
            return error;
        }
    }
}

fn invalid_request() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a smart HTTP request for this Git origin",
    )
}
