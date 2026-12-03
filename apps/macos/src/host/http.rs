//! Remote images use the framework’s external TLS profiles.

use std::io;
use std::time::Duration;

use futures_util::TryStreamExt;
use futures_util::future::BoxFuture;
use gpui::http_client::{
    AsyncBody, HttpClient, Inner, Method, RedirectPolicy, Request, RequestTimeout, Response, Url,
};
use hyper::header::HeaderValue;
use mobius::protocol::tls::external::permits_http_url;
use reqwest::Client;
use tokio::runtime::Handle;
use tokio_util::task::AbortOnDropHandle;

pub(crate) struct ImageClient {
    client: Client,
    runtime: &'static Handle,
    user_agent: HeaderValue,
}

impl ImageClient {
    pub(crate) fn new() -> anyhow::Result<Self> {
        let user_agent = HeaderValue::from_static(concat!("mobius/", env!("CARGO_PKG_VERSION")));
        let client = mobius::protocol::tls::external::http_client_builder(None)?
            .user_agent(&user_agent)
            .connect_timeout(Duration::from_secs(10))
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if permits_http_url(attempt.url()) {
                    reqwest::redirect::Policy::limited(100).redirect(attempt)
                } else {
                    attempt.error("remote images require HTTPS")
                }
            }))
            .build()?;
        let runtime = mobius_client::shared_runtime()?;
        Ok(Self {
            client,
            runtime,
            user_agent,
        })
    }
}

impl HttpClient for ImageClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        request: Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        use http_body_util::BodyExt as _;
        let (parts, body) = request.into_parts();
        // shortcut: only image GETs with redirects (100-hop bound); extend for a new consumer.
        if parts.method != Method::GET || !matches!(body.0, Inner::Empty) {
            return Box::pin(async {
                anyhow::bail!("the image client only accepts empty GET requests")
            });
        }
        if parts.extensions.get::<RedirectPolicy>() != Some(&RedirectPolicy::FollowAll) {
            return Box::pin(async {
                anyhow::bail!("the image client requires redirects to be enabled")
            });
        }
        let url = match Url::parse(&parts.uri.to_string()) {
            Ok(url) if permits_http_url(&url) => url,
            _ => return Box::pin(async { anyhow::bail!("remote images require HTTPS") }),
        };
        let mut request = self.client.get(url).headers(parts.headers);
        if let Some(timeout) = parts.extensions.get::<RequestTimeout>() {
            request = request.timeout(timeout.0);
        }
        let task = AbortOnDropHandle::new(self.runtime.spawn(async move {
            let response: Response<reqwest::Body> = request
                .send()
                .await
                .map_err(reqwest::Error::without_url)?
                .into();
            Ok(response.map(|body| {
                AsyncBody::from_reader(
                    body.into_data_stream()
                        .map_err(io::Error::other)
                        .into_async_read(),
                )
            }))
        }));
        Box::pin(async move { task.await? })
    }
}

#[cfg(test)]
mod tests;
