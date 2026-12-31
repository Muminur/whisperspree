//! Guarded outbound HTTP construction.
//!
//! Keeping the client constructor here makes it auditable that application
//! network traffic enters only through an explicit feature-owned request.

use reqwest::redirect;
use std::time::Duration;

/// Limits applied to every request made through one client.
#[derive(Debug, Clone, Copy)]
struct Policy {
    connect_timeout: Duration,
    /// Longest silence while waiting for the response or for its next chunk.
    read_timeout: Option<Duration>,
    redirects: Redirects,
    /// The domains, subdomains included, a request may be sent to. `None`
    /// leaves the host to the caller, who names a fixed API endpoint.
    hosts: Option<&'static [&'static str]>,
}

#[derive(Debug, Clone, Copy)]
enum Redirects {
    Refuse,
    /// Follow hops that pass [`is_safe`] and stay on the requested host or on
    /// one of these domains, subdomains included.
    Within(&'static [&'static str]),
}

/// The domains of the model host. `huggingface.co` answers every model request
/// with a redirect to its storage network below `hf.co`.
const MODEL_DOMAINS: &[&str] = &["huggingface.co", "hf.co"];

/// Model downloads: no overall deadline, but a stalled socket must fail.
const DOWNLOAD: Policy = Policy {
    connect_timeout: Duration::from_secs(10),
    read_timeout: Some(Duration::from_secs(30)),
    redirects: Redirects::Within(MODEL_DOMAINS),
    hosts: Some(MODEL_DOMAINS),
};

/// API calls under the caller's own deadline. A non-streaming completion stays
/// silent until it is finished, so a read timeout would cut long ones short.
/// The key header and the body must reach the named endpoint only.
const API: Policy = Policy {
    connect_timeout: Duration::from_secs(10),
    read_timeout: None,
    redirects: Redirects::Refuse,
    hosts: None,
};

/// The outbound invariant, for the first URL and every redirect hop alike.
fn is_safe(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn is_within(host: &str, domains: &[&str]) -> bool {
    domains.iter().any(|domain| {
        host.strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

/// Whether `url` is on the model host or its storage network. Model downloads
/// are sent nowhere else, whatever a manifest or an override says.
pub fn is_model_host(url: &reqwest::Url) -> bool {
    url.host_str()
        .is_some_and(|host| is_within(host, MODEL_DOMAINS))
}

#[derive(Debug, Clone)]
pub struct NetworkGuard {
    client: reqwest::Client,
    hosts: Option<&'static [&'static str]>,
}

#[derive(Debug, thiserror::Error)]
pub enum NetworkGuardError {
    #[error("HTTP client construction failed: {0}")]
    Client(#[from] reqwest::Error),
    #[error("outbound URL must be credential-free HTTPS")]
    UnsafeUrl,
    #[error("outbound host is not a model host")]
    UntrustedHost,
    #[error("the server redirected to a host that is not trusted")]
    UntrustedRedirect,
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
        let redirects = match policy.redirects {
            Redirects::Refuse => redirect::Policy::none(),
            Redirects::Within(domains) => redirect::Policy::custom(move |attempt| {
                if !is_safe(attempt.url()) {
                    return attempt.error(NetworkGuardError::UnsafeUrl);
                }
                let host = attempt.url().host_str();
                let requested = attempt.previous().first().and_then(|url| url.host_str());
                if host == requested || host.is_some_and(|host| is_within(host, domains)) {
                    redirect::Policy::default().redirect(attempt)
                } else {
                    attempt.error(NetworkGuardError::UntrustedRedirect)
                }
            }),
        };
        let mut builder = reqwest::Client::builder()
            .connect_timeout(policy.connect_timeout)
            .redirect(redirects);
        if let Some(read_timeout) = policy.read_timeout {
            builder = builder.read_timeout(read_timeout);
        }
        Ok(Self {
            client: builder.build()?,
            hosts: policy.hosts,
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
        if !is_safe(&url) {
            return Err(NetworkGuardError::UnsafeUrl);
        }
        // The first hop is held to the same hosts as every redirect.
        let trusted = |domains| url.host_str().is_some_and(|host| is_within(host, domains));
        if !self.hosts.is_none_or(trusted) {
            return Err(NetworkGuardError::UntrustedHost);
        }
        Ok(self.client.request(method, url))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_model_host, is_within, NetworkGuard, NetworkGuardError, Policy, Redirects, MODEL_DOMAINS,
    };
    use std::{fs, net::SocketAddr, path::Path, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };

    const SHORT: Duration = Duration::from_millis(300);
    /// Far above every timeout under test, so reaching it means "hung".
    const HUNG: Duration = Duration::from_secs(5);

    fn guard(connect_timeout: Duration, read_timeout: Option<Duration>) -> NetworkGuard {
        NetworkGuard::with_policy(Policy {
            connect_timeout,
            read_timeout,
            redirects: Redirects::Within(&[]),
            hosts: None,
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
        // Six writes 400 ms apart take longer than the 2 s read timeout, and
        // each gap can stall for 1.6 s before it is mistaken for silence.
        let address = server(chunks, Duration::from_millis(400)).await;
        let guard = guard(HUNG, Some(Duration::from_secs(2)));
        assert_eq!(download(&guard, address).await.unwrap(), b"abcde");
    }

    /// Answers one connection with `response`, keeping the socket open, and
    /// reports the first bytes the client sent.
    async fn answer_once(response: String) -> (SocketAddr, oneshot::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (report, received) = oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0_u8; 4096];
            let length = socket.read(&mut request).await.unwrap();
            request.truncate(length);
            socket.write_all(response.as_bytes()).await.unwrap();
            let _ = report.send(request);
            std::future::pending::<()>().await;
        });
        (address, received)
    }

    const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";

    fn redirect_to(location: &str) -> String {
        format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\ncontent-length: 0\r\n\r\n"
        )
    }

    #[tokio::test]
    async fn a_download_refuses_a_redirect_that_is_not_credential_free_https() {
        for prefix in ["http://", "https://user:pass@"] {
            let (target, reached) = answer_once(OK.into()).await;
            let (source, _) = answer_once(redirect_to(&format!("{prefix}{target}/x"))).await;
            let outcome = NetworkGuard::new()
                .unwrap()
                .client
                .get(format!("http://{source}/"))
                .send()
                .await;
            let error = outcome.expect_err(prefix);
            assert!(error.is_redirect(), "{error:?}");
            let hop = tokio::time::timeout(SHORT, reached).await;
            assert!(hop.is_err(), "{prefix} hop was made");
        }
    }

    #[tokio::test]
    async fn a_download_still_follows_an_https_redirect_to_its_cdn() {
        // The stand-in target speaks no TLS, so only the attempt is observable.
        let (target, reached) = answer_once(OK.into()).await;
        let (source, _) = answer_once(redirect_to(&format!("https://{target}/x"))).await;
        let _ = NetworkGuard::new()
            .unwrap()
            .client
            .get(format!("http://{source}/"))
            .send()
            .await;
        let hello = tokio::time::timeout(HUNG, reached).await;
        let hello = hello.expect("hop was not made").unwrap();
        assert_eq!(hello.first(), Some(&0x16), "expected a TLS handshake");
    }

    #[tokio::test]
    async fn a_download_refuses_a_redirect_to_a_host_that_is_not_the_model_hosts() {
        let (target, reached) = answer_once(OK.into()).await;
        let elsewhere = format!("https://localhost:{}/x", target.port());
        let (source, _) = answer_once(redirect_to(&elsewhere)).await;
        let outcome = NetworkGuard::new()
            .unwrap()
            .client
            .get(format!("http://{source}/"))
            .send()
            .await;
        let error = outcome.unwrap_err();
        assert!(error.is_redirect(), "{error:?}");
        let hop = tokio::time::timeout(SHORT, reached).await;
        assert!(hop.is_err(), "the hop was made");
    }

    #[test]
    fn the_model_domains_cover_the_storage_network_but_no_lookalikes() {
        for host in [
            "huggingface.co",
            "us.aws.cdn.hf.co",
            "cdn-lfs.huggingface.co",
        ] {
            assert!(is_within(host, MODEL_DOMAINS), "{host}");
        }
        for host in ["evilhf.co", "hf.co.example", "huggingface.co.example", "co"] {
            assert!(!is_within(host, MODEL_DOMAINS), "{host}");
        }
    }

    /// The guard protects model downloads only if they go through it. Clippy
    /// forbids every other client; this pins the policy that is chosen.
    #[test]
    fn model_downloads_use_the_guarded_download_client() {
        let source = include_str!("../asr/model_manager.rs");
        assert!(source.contains("NetworkGuard::new()?.request(&url)?.send()"));
        assert_eq!(source.matches(".send()").count(), 1);
    }

    #[tokio::test]
    async fn an_api_call_never_follows_a_redirect_with_its_key_and_body() {
        let (target, reached) = answer_once(OK.into()).await;
        let (source, _) = answer_once(redirect_to(&format!("https://{target}/x"))).await;
        let response = NetworkGuard::for_api()
            .unwrap()
            .client
            .post(format!("http://{source}/"))
            .header("x-api-key", "not-a-real-key")
            .body("dictation")
            .send()
            .await;
        let hop = tokio::time::timeout(SHORT, reached).await;
        assert!(hop.is_err(), "the redirect was followed");
        assert_eq!(response.unwrap().status(), 307);
    }

    /// The `#[allow]` on the constructor only means something while clippy is
    /// told to forbid the other ways of building a client.
    #[test]
    fn clippy_is_configured_to_forbid_clients_built_outside_the_guard() {
        let config = include_str!("../../clippy.toml");
        for method in [
            "reqwest::get",
            "reqwest::Client::new",
            "reqwest::Client::builder",
            "reqwest::ClientBuilder::new",
            "reqwest::ClientBuilder::build",
        ] {
            assert!(config.contains(&format!("\"{method}\"")), "{method}");
        }
    }

    /// Clippy cannot name a `Default` impl, so that route is checked here.
    #[test]
    fn no_source_file_builds_a_reqwest_client_through_default() {
        let mut pending = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                for entry in fs::read_dir(&path).unwrap() {
                    pending.push(entry.unwrap().path());
                }
            } else if !path.ends_with("network/guard.rs") {
                let source = fs::read_to_string(&path).unwrap();
                let builds = source.contains("Client::default(")
                    || source.contains("ClientBuilder::default(");
                assert!(!(source.contains("reqwest") && builds), "{path:?}");
            }
        }
    }

    #[test]
    fn construction_does_not_send_a_request() {
        NetworkGuard::new().expect("client construction must not perform network I/O");
    }

    #[test]
    fn a_download_request_is_refused_for_a_host_that_is_not_a_model_host() {
        let guard = NetworkGuard::new().unwrap();
        for url in [
            "https://models.example.invalid/ggml-tiny.bin",
            "https://huggingface.co.example.invalid/ggml-tiny.bin",
            "https://evilhf.co/ggml-tiny.bin",
            "https://127.0.0.1/ggml-tiny.bin",
        ] {
            assert!(
                matches!(guard.request(url), Err(NetworkGuardError::UntrustedHost)),
                "must refuse {url}"
            );
            assert!(!is_model_host(&reqwest::Url::parse(url).unwrap()), "{url}");
        }
        for url in [
            "https://huggingface.co/org/repo/resolve/main/ggml-tiny.bin",
            "https://HuggingFace.co/org/repo/resolve/main/ggml-tiny.bin",
            "https://us.aws.cdn.hf.co/blob",
        ] {
            assert!(guard.request(url).is_ok(), "must accept {url}");
            assert!(is_model_host(&reqwest::Url::parse(url).unwrap()), "{url}");
        }
        // An API call names its own endpoint; its client refuses redirects.
        let api = NetworkGuard::for_api().unwrap();
        assert!(api.request("https://api.example.invalid/v1").is_ok());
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
