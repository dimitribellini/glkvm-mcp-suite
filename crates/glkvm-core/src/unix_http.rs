//! Minimal async HTTP/1.1 client over Unix domain sockets (`hyper` + `tokio::net::UnixStream`).

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use tokio::net::UnixStream;

/// Raw HTTP response over a Unix domain socket.
#[derive(Debug, Clone)]
pub struct UnixHttpResponse {
    pub status: StatusCode,
    pub body: Bytes,
}

/// Async HTTP/1.1 client targeting a single Unix domain socket path.
#[derive(Debug, Clone)]
pub struct UnixHttpClient {
    socket_path: PathBuf,
}

impl UnixHttpClient {
    /// Construct a client targeting `socket_path`.
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    /// Return the configured Unix socket path.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Send an HTTP request over the Unix socket and return status + full body bytes.
    pub async fn request(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<(Bytes, &'static str)>,
    ) -> Result<UnixHttpResponse> {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .with_context(|| format!("connect to unix socket {}", self.socket_path.display()))?;
        let io = TokioIo::new(stream);

        let (mut sender, conn) = http1::handshake(io)
            .await
            .with_context(|| format!("HTTP/1.1 handshake on {}", self.socket_path.display()))?;

        tokio::spawn(async move {
            if let Err(err) = conn.await {
                tracing::debug!(error = %err, "unix HTTP connection closed");
            }
        });

        let mut builder = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(http::header::HOST, "localhost");

        let payload = if let Some((bytes, content_type)) = body {
            builder = builder.header(http::header::CONTENT_TYPE, content_type);
            bytes
        } else {
            Bytes::new()
        };

        let req = builder
            .body(Full::new(payload))
            .context("build unix HTTP request")?;

        let resp = sender
            .send_request(req)
            .await
            .with_context(|| format!("send request to {}", path_and_query))?;

        let status = resp.status();
        let body = resp
            .into_body()
            .collect()
            .await
            .context("read unix HTTP response body")?
            .to_bytes();

        Ok(UnixHttpResponse { status, body })
    }

    /// Perform an HTTP `GET` and assert `2xx` status, returning raw bytes.
    pub async fn get_bytes(&self, path_and_query: &str) -> Result<Bytes> {
        let resp = self.request(Method::GET, path_and_query, None).await?;
        if !resp.status.is_success() {
            let text = String::from_utf8_lossy(&resp.body);
            bail!(
                "GET {} on {} failed with {}: {}",
                path_and_query,
                self.socket_path.display(),
                resp.status,
                text.trim()
            );
        }
        Ok(resp.body)
    }

    /// Perform an HTTP `GET` and deserialize the JSON body.
    pub async fn get_json<T: DeserializeOwned>(&self, path_and_query: &str) -> Result<T> {
        let bytes = self.get_bytes(path_and_query).await?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("parse JSON from GET {path_and_query}"))
    }

    /// Perform an HTTP `POST` (optional raw body) and return raw response bytes.
    pub async fn post_bytes(
        &self,
        path_and_query: &str,
        body: Option<(Bytes, &'static str)>,
    ) -> Result<Bytes> {
        let resp = self.request(Method::POST, path_and_query, body).await?;
        if !resp.status.is_success() {
            let text = String::from_utf8_lossy(&resp.body);
            bail!(
                "POST {} on {} failed with {}: {}",
                path_and_query,
                self.socket_path.display(),
                resp.status,
                text.trim()
            );
        }
        Ok(resp.body)
    }

    /// Perform an HTTP `POST` and deserialize the JSON response.
    pub async fn post_json<T: DeserializeOwned>(
        &self,
        path_and_query: &str,
        body: Option<(Bytes, &'static str)>,
    ) -> Result<T> {
        let bytes = self.post_bytes(path_and_query, body).await?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("parse JSON from POST {path_and_query}"))
    }
}

/// Percent-encode a query parameter value according to RFC 3986 unreserved characters.
pub fn encode_query_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_query_components() {
        assert_eq!(
            encode_query_component("hello world!\n&="),
            "hello%20world%21%0A%26%3D"
        );
    }
}
