use super::*;

pub(super) async fn respond(request: Request<Incoming>) -> Response<BoxBody<Bytes, Infallible>> {
    let path = request.uri().path();
    if path.starts_with("/redirect/") || path == "/download/chain" {
        let target =
            url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
                .find(|(name, _)| name == "target")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_else(|| {
                    "https://public.test/download/echo?signature=upstream-issued".into()
                });
        return Response::builder()
            .status(StatusCode::FOUND)
            .header("location", target)
            .body(Full::new(Bytes::new()).boxed())
            .unwrap();
    }
    if path == "/download/oversized" {
        return Response::builder()
            .header(
                "content-length",
                super::super::redirect::MAX_REDIRECT_BODY_BYTES + 1,
            )
            .body(BodyExt::boxed(StreamBody::new(futures::stream::pending())))
            .unwrap();
    }
    if matches!(path, "/download/chunked" | "/download/slow") {
        use futures::StreamExt;
        let body = if path == "/download/chunked" {
            let chunk = Bytes::from(vec![b'x'; 1024 * 1024]);
            let count = super::super::redirect::MAX_REDIRECT_BODY_BYTES / chunk.len() + 1;
            BodyExt::boxed(StreamBody::new(futures::stream::iter(
                (0..count).map(move |_| Ok(Frame::data(chunk.clone()))),
            )))
        } else {
            BodyExt::boxed(StreamBody::new(
                futures::stream::once(async { Ok(Frame::data(Bytes::from_static(b"first"))) })
                    .chain(futures::stream::pending()),
            ))
        };
        return Response::new(body);
    }
    assert_eq!(request.method(), Method::GET);
    assert_eq!(request.headers()[HOST], "public.test");
    assert!(
        request
            .headers()
            .keys()
            .all(|name| matches!(name.as_str(), "host" | "accept" | "accept-encoding"))
    );
    let path = request.uri().to_string();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    assert!(body.is_empty());
    Response::new(Full::new(Bytes::from(path)).boxed())
}

struct DownloadPolicy {
    calls: AtomicUsize,
    allow_any_target: bool,
}

struct RedirectUpstream(TestUpstream);

#[async_trait]
impl UpstreamResolver for RedirectUpstream {
    async fn resolve(&self, host: &str, port: u16) -> Result<ResolvedUpstream> {
        assert_ne!(host, "private.test", "private services must never use DNS");
        if matches!(host, "api.test" | "public.test") {
            self.0.resolve(host, port).await
        } else {
            PublicUpstreamResolver.resolve(host, port).await
        }
    }
}

#[async_trait]
impl EgressRedirectPolicy for DownloadPolicy {
    async fn allow_redirect(
        &self,
        identity: &EgressIdentity,
        source: &EgressDestination,
        status: StatusCode,
        target: &reqwest::Url,
    ) -> Result<bool, EgressError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(identity.sandbox_id == "redirect-test"
            && source.host == "api.test"
            && source.path.split('?').next() == Some("/redirect/authorized")
            && status == StatusCode::FOUND
            && (self.allow_any_target || target.host_str() == Some("public.test")))
    }
}

struct RedirectProxy {
    address: SocketAddr,
    client: reqwest::Client,
    placeholder: String,
    policy: Arc<DownloadPolicy>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl RedirectProxy {
    async fn start(upstream: &Upstream, enabled: bool, allow_any_target: bool) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let (ca_pem, tls) = tls_configuration(vec!["api.test".into()])?;
        let placeholder = format!("{PLACEHOLDER_PREFIX}0123456789abcdef0123456789abcdef");
        let redirect_policy = Arc::new(DownloadPolicy {
            calls: AtomicUsize::new(0),
            allow_any_target,
        });
        let mut config = policy();
        config.networking = SandboxNetworkPolicy::Limited {
            allowed_hosts: vec!["api.test".into(), "private.test".into()],
        };
        let mut session = ProxySession::new_with_redirect_policy(
            identity("redirect-test"),
            config,
            Some(TestResolver::new()),
            tls,
            &HashMap::from([("TEST_API_KEY".into(), placeholder.clone())]),
            enabled.then(|| redirect_policy.clone() as Arc<dyn EgressRedirectPolicy>),
        )?;
        Arc::get_mut(&mut session.state).unwrap().upstream =
            Arc::new(RedirectUpstream(upstream.config.clone()));
        let session = session.with_http_stream("private.test", || async {
            panic!("redirect reached a private service")
        })?;
        let authorizer = Arc::new(TestProxyAuthorizer {
            sessions: HashMap::from([("password".into(), session)]),
            ca_pem: ca_pem.clone(),
            calls: AtomicUsize::new(0),
        });
        let cancel = CancellationToken::new();
        let task = tokio::spawn(serve_connect_proxy(listener, authorizer, cancel.clone()));
        let client = reqwest::Client::builder()
            .proxy(
                reqwest::Proxy::https(format!("http://{address}"))?
                    .basic_auth("sandbox", "password"),
            )
            .add_root_certificate(reqwest::Certificate::from_pem(ca_pem.as_bytes())?)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            address,
            client,
            placeholder,
            policy: redirect_policy,
            cancel,
            task,
        })
    }

    fn download(&self, target: &str) -> reqwest::RequestBuilder {
        self.client
            .get("https://api.test/redirect/authorized")
            .query(&[("target", target)])
    }

    async fn shutdown(self) -> Result<()> {
        self.cancel.cancel();
        self.task.await??;
        Ok(())
    }
}

#[tokio::test]
async fn approved_redirect_streams_the_exact_url_without_original_headers_or_body() -> Result<()> {
    let upstream = Upstream::start().await?;
    let proxy = RedirectProxy::start(&upstream, true, false).await?;
    let response = proxy
        .client
        .get("https://api.test/redirect/authorized")
        .bearer_auth(&proxy.placeholder)
        .header("cookie", "private-cookie")
        .header("x-api-key", &proxy.placeholder)
        .header("x-private", "private-header")
        .body("private-body")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.text().await?,
        "/download/echo?signature=upstream-issued"
    );
    assert_eq!(proxy.policy.calls.load(Ordering::SeqCst), 1);
    let (_, response) = send_proxy_request(
        proxy.address,
        &proxy_connect_request("password").replace("api.test", "public.test"),
    )
    .await?;
    assert!(response.starts_with("HTTP/1.1 502"), "{response}");
    proxy.shutdown().await
}

#[tokio::test]
async fn redirect_responses_filter_cookies_using_the_target_host() -> Result<()> {
    let upstream = Upstream::start().await?;
    let proxy = RedirectProxy::start(&upstream, true, true).await?;
    for (host, has_cookies) in [("api.test", false), ("public.test", true)] {
        let response = proxy
            .download(&format!("https://{host}/credentials"))
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(response.headers().contains_key(SET_COOKIE), has_cookies);
        assert_eq!(response.text().await?, "anonymous");
    }
    proxy.shutdown().await
}

#[tokio::test]
async fn redirects_require_opt_in_and_original_resource_and_target_authorization() -> Result<()> {
    let upstream = Upstream::start().await?;
    for (enabled, path, method, target, calls) in [
        (false, "/redirect/authorized", Method::GET, None, 0),
        (true, "/redirect/other-repository", Method::GET, None, 1),
        (
            true,
            "/redirect/authorized",
            Method::GET,
            Some("https://api.test/download/echo"),
            1,
        ),
        (true, "/redirect/authorized", Method::POST, None, 0),
    ] {
        let proxy = RedirectProxy::start(&upstream, enabled, false).await?;
        let mut request = proxy
            .client
            .request(method, format!("https://api.test{path}"));
        if let Some(target) = target {
            request = request.query(&[("target", target)]);
        }
        let response = request.send().await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(proxy.policy.calls.load(Ordering::SeqCst), calls);
        proxy.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn redirect_safety_checks_apply_even_when_the_policy_approves_any_target() -> Result<()> {
    let upstream = Upstream::start().await?;
    let proxy = RedirectProxy::start(&upstream, true, true).await?;
    for target in [
        "http://public.test/download/echo",
        "https://public.test:8443/download/echo",
        "https://user:password@public.test/download/echo",
        "https://public.test/download/echo#fragment",
        "https://127.0.0.1/download/echo",
        "https://localhost/download/echo",
        "https://private.test/download/echo",
        "https://public.test/download/chain",
    ] {
        let response = proxy.download(target).send().await?;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{target}");
    }
    proxy.shutdown().await
}

#[tokio::test]
async fn redirect_downloads_enforce_declared_and_streamed_size_limits() -> Result<()> {
    let upstream = Upstream::start().await?;
    let proxy = RedirectProxy::start(&upstream, true, false).await?;
    let response = proxy
        .download("https://public.test/download/oversized")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let response = proxy
        .download("https://public.test/download/chunked")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.bytes().await.is_err());
    proxy.shutdown().await
}

#[tokio::test]
async fn redirect_download_timeout_includes_the_streamed_body() -> Result<()> {
    let upstream = Upstream::start().await?;
    let proxy = RedirectProxy::start(&upstream, true, false).await?;
    let mut response = proxy
        .download("https://public.test/download/slow")
        .send()
        .await?;
    assert_eq!(
        response.chunk().await?.as_deref(),
        Some(b"first".as_slice())
    );
    tokio::time::pause();
    tokio::time::advance(IO_TIMEOUT + Duration::from_secs(1)).await;
    tokio::time::resume();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), response.bytes())
            .await?
            .is_err()
    );
    proxy.shutdown().await
}
