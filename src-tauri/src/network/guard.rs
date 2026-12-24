//! Guarded outbound HTTP construction.
//!
//! Keeping the client constructor here makes it auditable that application
//! network traffic enters only through an explicit feature-owned request.

use std::time::Duration;

/// Limits applied to every request made through one client.
#[derive(Debug, Clone, Copy)]
struct Policy {
    connect_timeout: Duration,
    /// Longest silence while waiting for the response or for its next chunk.
    read_timeout: Option<Duration>,
}

/// Model downloads: no overall deadline, but a stalled socket must fail.
const DOWNLOAD: Policy = Policy {
    connect_timeout: Duration::from_secs(10),
    read_timeout: Some(Duration::from_secs(30)),
};

/// API calls under the caller's own deadline. A non-streaming completion stays
/// silent until it is finished, so a read timeout would cut long ones short.
const API: Policy = Policy {
    connect_timeout: Duration::from_secs(10),
    read_timeout: None,
};

#[derive(Debug, Clone)]
pub struct NetworkGuard {
    client: reqwest::Client,
}

#[derive(Debug, thiserror::Error)]
pub enum NetworkGuardError {
    #[error("HTTP client construction failed: {0}")]
    Client(#[from] reqwest::Error),
    #[error("outbound URL must be credential-free HTTPS")]
    UnsafeUrl,
}

impl NetworkGuard {
    /// A client for large downloads that fails once the server goes silent.
    pub fn new() -> Result<Self, NetworkGuardError> {
        Self::with_policy(DOWNLOAD)
    }

    /// A client for API calls that the caller bounds with its own deadline.
    pub fn for_api() -> Result<Self, NetworkGuardError> {
        Self::with_policy(API)
    }

    // This is the single audited reqwest construction point. Call sites must use
    // `NetworkGuard::request`, so the crate-wide lint remains enforced elsewhere.
    #[allow(clippy::disallowed_methods)]
    fn with_policy(policy: Policy) -> Result<Self, NetworkGuardError> {
        let mut builder = reqwest::Client::builder().connect_timeout(policy.connect_timeout);
        if let Some(read_timeout) = policy.read_timeout {
            builder = builder.read_timeout(read_timeout);
        }
        Ok(Self {
            client: builder.build()?,
        })
    }

    pub fn request(&self, url: &str) -> Result<reqwest::RequestBuilder, NetworkGuardError> {
        self.request_method(url, reqwest::Method::GET)
    }

    pub fn request_method(
        &self,
        url: &str,
        method: reqwest::Method,
    ) -> Result<reqwest::RequestBuilder, NetworkGuardError> {
        let url = reqwest::Url::parse(url).map_err(|_| NetworkGuardError::UnsafeUrl)?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(NetworkGuardError::UnsafeUrl);
        }
        Ok(self.client.request(method, url))
    }
}

#[cfg(test)]
mod tests {
    use super::{NetworkGuard, Policy};
    use std::{net::SocketAddr, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    const SHORT: Duration = Duration::from_millis(300);
    /// Far above every timeout under test, so reaching it means "hung".
    const HUNG: Duration = Duration::from_secs(5);

    fn guard(connect_timeout: Duration, read_timeout: Option<Duration>) -> NetworkGuard {
        NetworkGuard::with_policy(Policy {
            connect_timeout,
            read_timeout,
        })
        .unwrap()
    }

    /// Accepts one connection, writes each chunk `gap` apart, then goes silent
    /// with the socket still open.
    async fn server(chunks: &'static [&'static [u8]], gap: Duration) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            for chunk in chunks {
                tokio::time::sleep(gap).await;
                socket.write_all(chunk).await.unwrap();
            }
            std::future::pending::<()>().await;
        });
        address
    }

    async fn download(
        guard: &NetworkGuard,
        address: SocketAddr,
    ) -> Result<Vec<u8>, reqwest::Error> {
        let mut response = guard
            .client
            .get(format!("http://{address}/"))
            .send()
            .await?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    #[tokio::test]
    async fn ec_1_2_a_stalled_tls_handshake_fails_instead_of_hanging() {
        let address = server(&[], Duration::ZERO).await;
        let request = guard(SHORT, None)
            .request(&format!("https://{address}/model.bin"))
            .unwrap();
        let outcome = tokio::time::timeout(HUNG, request.send()).await;
        let error = outcome.expect("still connecting").unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
    }

    #[tokio::test]
    async fn ec_1_2_a_silent_server_fails_instead_of_hanging() {
        let address = server(&[], Duration::ZERO).await;
        let guard = guard(HUNG, Some(SHORT));
        let outcome = tokio::time::timeout(HUNG, download(&guard, address)).await;
        let error = outcome.expect("still waiting for headers").unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
    }

    #[tokio::test]
    async fn ec_1_2_a_response_that_stops_mid_body_fails_instead_of_hanging() {
        let chunks: &[&[u8]] = &[b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nabc"];
        let address = server(chunks, Duration::ZERO).await;
        let guard = guard(HUNG, Some(SHORT));
        let outcome = tokio::time::timeout(HUNG, download(&guard, address)).await;
        let error = outcome.expect("still waiting for the body").unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
    }

    #[tokio::test]
    async fn ec_1_2_a_slow_but_steady_download_outlives_the_read_timeout() {
        let chunks: &[&[u8]] = &[
            b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n",
            b"a",
            b"b",
            b"c",
            b"d",
            b"e",
        ];
        let address = server(chunks, Duration::from_millis(250)).await;
        let guard = guard(HUNG, Some(Duration::from_secs(1)));
        assert_eq!(download(&guard, address).await.unwrap(), b"abcde");
    }

    #[test]
    fn construction_does_not_send_a_request() {
        NetworkGuard::new().expect("client construction must not perform network I/O");
    }

    #[test]
    fn request_rejects_insecure_or_credentialed_urls_before_network_io() {
        let guard = NetworkGuard::new().unwrap();
        for url in [
            "http://models.example.invalid/model.bin",
            "https://user:pass@models.example.invalid/model.bin",
        ] {
            assert!(guard.request(url).is_err(), "must reject {url}");
        }
    }
}
