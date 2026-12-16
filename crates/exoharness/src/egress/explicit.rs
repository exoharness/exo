use super::*;
use base64::Engine;
use std::net::Ipv4Addr;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

const MAX_PROXY_PASSWORD_BYTES: usize = 8 * 1024;

/// Authenticates Basic proxy credentials and selects the sandbox session.
/// Return `None` to reject access (407) or an error if authorization is unavailable (503).
#[async_trait]
pub trait ProxyAuthorizer: Send + Sync {
    async fn authorize(
        &self,
        username: &str,
        password: &str,
        host: &str,
    ) -> Result<Option<ProxySession>>;
}

/// Authorized sandbox policy, TLS configuration, and credential placeholders.
#[derive(Clone)]
pub struct ProxySession {
    pub(super) state: Arc<State>,
    pub(super) tls: TlsAcceptor,
}

struct PinnedHttpsUpstream {
    host: String,
    addresses: Vec<SocketAddr>,
    root_certificate: Option<reqwest::Certificate>,
}

/// One intercepted HTTPS origin forwarded to HTTP on 127.0.0.1 by the proxy.
pub struct LoopbackHttpUpstream {
    pub host: String,
    pub port: u16,
    pub path_prefix: String,
    pub credential_binding: String,
    /// Allowed authentication header names and their exact prefix before the credential.
    pub credential_headers: HashMap<http::HeaderName, String>,
}

struct LoopbackHttp {
    route: LoopbackHttpUpstream,
    placeholders: HashSet<String>,
    validator: Option<Arc<dyn EgressRequestValidator>>,
    upstream: Arc<dyn UpstreamResolver>,
}

#[async_trait]
impl UpstreamResolver for LoopbackHttp {
    async fn resolve(&self, host: &str, port: u16) -> Result<ResolvedUpstream> {
        ensure!(
            !host.eq_ignore_ascii_case(&self.route.host),
            "loopback requires an intercepted request"
        );
        self.upstream.resolve(host, port).await
    }

    async fn resolve_http(
        &self,
        destination: &EgressDestination,
        url: &mut reqwest::Url,
    ) -> Result<ResolvedUpstream> {
        if destination.host != self.route.host {
            return self.upstream.resolve_http(destination, url).await;
        }
        ensure!(
            url.scheme() == "https",
            "loopback requires TLS interception"
        );
        let endpoint = SocketAddr::from((Ipv4Addr::LOCALHOST, self.route.port));
        let mut target = reqwest::Url::parse(&format!("http://{endpoint}"))?;
        target.set_path(url.path());
        target.set_query(url.query());
        *url = target;
        Ok(ResolvedUpstream {
            addresses: vec![endpoint],
            root_certificate: None,
        })
    }
}

impl EgressRequestValidator for LoopbackHttp {
    fn validate_request(
        &self,
        destination: &EgressDestination,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<(), EgressError> {
        if let Some(validator) = &self.validator {
            validator.validate_request(destination, headers, body)?;
        }
        if destination.host != self.route.host {
            return Ok(());
        }
        let path = destination.path.split('?').next().unwrap_or_default();
        let mut forwarded = headers.clone();
        strip_hop_headers(&mut forwarded)?;
        let mut authenticated = false;
        for (name, value) in &forwarded {
            if let Some(prefix) = self.route.credential_headers.get(name) {
                let placeholder = value.to_str().ok().and_then(|v| v.strip_prefix(prefix));
                if authenticated || !placeholder.is_some_and(|key| self.placeholders.contains(key))
                {
                    return Err(EgressError::Denied(anyhow!("invalid credential header")));
                }
                authenticated = true;
            } else if crate::egress_credentials::has_placeholder(name, value)? {
                return Err(EgressError::Denied(anyhow!("unexpected credential header")));
            }
        }
        if !authenticated || !path.starts_with(&self.route.path_prefix) || path.contains('%') {
            return Err(EgressError::Denied(anyhow!(
                "unauthorized loopback request"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl UpstreamResolver for PinnedHttpsUpstream {
    async fn resolve(&self, host: &str, port: u16) -> Result<ResolvedUpstream> {
        if !self.host.eq_ignore_ascii_case(host) {
            return PublicUpstreamResolver.resolve(host, port).await;
        }
        ensure!(port == 443, "pinned HTTPS upstream requires port 443");
        Ok(ResolvedUpstream {
            addresses: self.addresses.clone(),
            root_certificate: self.root_certificate.clone(),
        })
    }
}

#[cfg(test)]
#[tokio::test]
async fn pinned_https_upstream_is_limited_to_one_host_and_port() -> Result<()> {
    let endpoint = SocketAddr::from(([10, 4, 3, 2], 443));
    let resolver = PinnedHttpsUpstream {
        host: "private.example".into(),
        addresses: vec![endpoint],
        root_certificate: None,
    };
    assert_eq!(
        resolver.resolve("PRIVATE.EXAMPLE", 443).await?.addresses,
        vec![endpoint]
    );
    assert!(resolver.resolve("private.example", 80).await.is_err());
    assert!(resolver.resolve("127.0.0.1", 443).await.is_err());
    Ok(())
}

impl ProxySession {
    /// Opt in before sharing the session. The caller selects the local service and
    /// credential policy. Raw connections and redirect downloads cannot use this route.
    pub fn with_loopback_http_upstream(mut self, route: LoopbackHttpUpstream) -> Result<Self> {
        let state = Arc::get_mut(&mut self.state).context("proxy session already shared")?;
        ensure!(
            route.port != 0
                && route.path_prefix.starts_with('/')
                && route.path_prefix.ends_with('/')
                && !route.credential_headers.is_empty(),
            "invalid loopback route"
        );
        let placeholders: HashSet<_> = state
            .bindings
            .iter()
            .filter(|b| b.config.name == route.credential_binding && b.permits_host(&route.host))
            .map(|b| b.placeholder.clone())
            .collect();
        ensure!(
            state.hosts.contains(&route.host) && !placeholders.is_empty(),
            "loopback upstream requires an intercepted host with a credential binding"
        );
        let upstream = Arc::new(LoopbackHttp {
            route,
            placeholders,
            validator: state.request_validator.take(),
            upstream: state.upstream.clone(),
        });
        state.request_validator = Some(upstream.clone());
        state.upstream = upstream;
        Ok(self)
    }

    /// Pins a single policy-authorized hostname to private HTTPS addresses chosen
    /// by the trusted proxy authorizer. TLS still verifies the requested hostname.
    pub fn with_pinned_https_upstream(
        mut self,
        host: &str,
        addresses: Vec<Ipv4Addr>,
        root_certificate: Option<reqwest::Certificate>,
    ) -> Result<Self> {
        ensure!(
            !host.is_empty()
                && host.parse::<std::net::IpAddr>().is_err()
                && host.split('.').all(|label| {
                    !label.is_empty()
                        && label.len() <= 63
                        && label
                            .as_bytes()
                            .first()
                            .is_some_and(u8::is_ascii_alphanumeric)
                        && label
                            .as_bytes()
                            .last()
                            .is_some_and(u8::is_ascii_alphanumeric)
                        && label
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                }),
            "pinned HTTPS upstream requires a DNS hostname"
        );
        ensure!(
            !addresses.is_empty() && addresses.iter().all(Ipv4Addr::is_private),
            "pinned HTTPS upstream requires private IPv4 addresses"
        );
        let state = Arc::get_mut(&mut self.state)
            .context("pinned HTTPS upstream must be set before sharing the proxy session")?;
        let host = host.to_ascii_lowercase();
        ensure!(
            state.hosts.contains(&host),
            "pinned HTTPS upstream must be intercepted by the proxy policy"
        );
        state.upstream = Arc::new(PinnedHttpsUpstream {
            host,
            addresses: addresses
                .into_iter()
                .map(|address| (address, 443).into())
                .collect(),
            root_certificate,
        });
        Ok(self)
    }

    pub fn new(
        identity: EgressIdentity,
        policy: EgressPolicy,
        resolver: Option<Arc<dyn EgressCredentialResolver>>,
        tls: TlsAcceptor,
        placeholders: &HashMap<String, String>,
    ) -> Result<Self> {
        Self::new_with_redirect_policy(identity, policy, resolver, tls, placeholders, None)
    }

    /// Installs a trusted redirect policy without allowing direct sandbox access
    /// to its download hosts. `None` preserves upstream redirects unchanged.
    pub fn new_with_redirect_policy(
        identity: EgressIdentity,
        policy: EgressPolicy,
        resolver: Option<Arc<dyn EgressCredentialResolver>>,
        tls: TlsAcceptor,
        placeholders: &HashMap<String, String>,
        redirect_policy: Option<Arc<dyn EgressRedirectPolicy>>,
    ) -> Result<Self> {
        Self::new_with_policies(
            identity,
            policy,
            resolver,
            tls,
            placeholders,
            redirect_policy,
            None,
        )
    }

    /// Configures optional redirect handling and validation of intercepted HTTP requests.
    pub fn new_with_policies(
        identity: EgressIdentity,
        policy: EgressPolicy,
        resolver: Option<Arc<dyn EgressCredentialResolver>>,
        tls: TlsAcceptor,
        placeholders: &HashMap<String, String>,
        redirect_policy: Option<Arc<dyn EgressRedirectPolicy>>,
        request_validator: Option<Arc<dyn EgressRequestValidator>>,
    ) -> Result<Self> {
        let mut state = State::new_with_placeholders(
            identity,
            policy,
            resolver,
            Arc::new(PublicUpstreamResolver),
            Some(placeholders),
            None,
        )?;
        state.redirect_policy = redirect_policy;
        state.request_validator = request_validator;
        Ok(Self {
            state: Arc::new(state),
            tls,
        })
    }
}

struct FixedAuthorizer {
    password: String,
    session: ProxySession,
}

#[async_trait]
impl ProxyAuthorizer for FixedAuthorizer {
    async fn authorize(
        &self,
        username: &str,
        password: &str,
        _host: &str,
    ) -> Result<Option<ProxySession>> {
        Ok((username == "exo" && password == self.password).then(|| self.session.clone()))
    }
}

/// Serves CONNECT requests, selecting a session through the authorizer before
/// accepting each tunnel. The session's policy is enforced before forwarding.
pub async fn serve_connect_proxy(
    listener: TcpListener,
    authorizer: Arc<dyn ProxyAuthorizer>,
    shutdown: CancellationToken,
) -> Result<()> {
    serve_explicit(listener, authorizer, shutdown, false, MAX_CONNECTIONS).await
}

pub struct ExplicitProxy {
    pub environment: HashMap<String, String>,
    pub ca_pem: String,
    pub ca_path: String,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<Result<()>>,
}

impl ExplicitProxy {
    pub async fn start(
        identity: EgressIdentity,
        policy: EgressPolicy,
        resolver: Option<Arc<dyn EgressCredentialResolver>>,
        listener: TcpListener,
        advertised_host: &str,
    ) -> Result<Self> {
        let state = State::new(identity, policy, resolver, Arc::new(PublicUpstreamResolver))?;
        Self::with_listener(state, listener, advertised_host).await
    }

    pub(super) async fn with_listener(
        state: State,
        listener: TcpListener,
        advertised_host: &str,
    ) -> Result<Self> {
        let password = uuid::Uuid::new_v4().simple().to_string();
        let proxy_url = format!(
            "http://exo:{password}@{advertised_host}:{}",
            listener.local_addr()?.port()
        );
        let (ca_pem, tls) = tls_configuration(state.hosts.iter().cloned().collect())?;
        let ca_path = format!("/tmp/exo-egress-{}.pem", uuid::Uuid::new_v4().simple());
        let mut environment: HashMap<_, _> = state
            .bindings
            .iter()
            .map(|binding| {
                (
                    binding.config.environment_variable.clone(),
                    binding.placeholder.clone(),
                )
            })
            .collect();
        environment.extend(guest_proxy_environment(&proxy_url, &ca_path));
        let cancel = CancellationToken::new();
        let task = tokio::spawn(serve_explicit(
            listener,
            Arc::new(FixedAuthorizer {
                password,
                session: ProxySession {
                    state: Arc::new(state),
                    tls,
                },
            }),
            cancel.clone(),
            true,
            MAX_CONNECTIONS,
        ));
        Ok(Self {
            environment,
            ca_pem,
            ca_path,
            cancel,
            task,
        })
    }

    pub fn command(&self, command: &crate::SandboxCommand) -> Result<crate::SandboxCommand> {
        ensure!(
            !self.is_closed(),
            "sandbox credential proxy is closed; acquire the sandbox again"
        );
        let mut command = command.clone();
        command.env.extend(self.environment.clone());
        Ok(command)
    }

    pub fn is_closed(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn close(&self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

impl Drop for ExplicitProxy {
    fn drop(&mut self) {
        self.close();
    }
}

pub(super) async fn serve_explicit(
    listener: TcpListener,
    authorizer: Arc<dyn ProxyAuthorizer>,
    cancel: CancellationToken,
    allow_http: bool,
    max_connections: usize,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    let permits = Arc::new(Semaphore::new(max_connections));
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if !matches!(result, Ok(Ok(()))) {
                    tracing::debug!("explicit egress connection closed with an error");
                }
            }
            incoming = listener.accept() => {
                let (mut stream, _) = match incoming {
                    Ok(incoming) => incoming,
                    Err(error) => {
                        tracing::debug!(%error, "explicit egress accept failed; retrying");
                        if !super::transport::retry_after_error(&cancel).await {
                            break;
                        }
                        continue;
                    }
                };
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        result = tokio::time::timeout(Duration::from_secs(1), async {
                            stream.write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                            ).await?;
                            stream.shutdown().await
                        }) => {
                            if !matches!(result, Ok(Ok(()))) {
                                tracing::debug!("could not send proxy overload response");
                            }
                        }
                    }
                    continue;
                };
                tasks.spawn(explicit_connection(stream, authorizer.clone(), cancel.clone(), Arc::new(permit), allow_http));
            }
        }
    }
    cancel.cancel();
    tasks.shutdown().await;
    Ok(())
}

fn error_response(status: StatusCode) -> Response<ProxyBody> {
    let body = Full::new(Bytes::from_static(
        b"sandbox proxy request denied or upstream unavailable\n",
    ))
    .map_err(|never| -> ProxyError { match never {} })
    .boxed();
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        response.headers_mut().insert(
            "proxy-authenticate",
            HeaderValue::from_static("Basic realm=\"Exo\""),
        );
    }
    response
}

async fn explicit_connection(
    stream: TcpStream,
    authorizer: Arc<dyn ProxyAuthorizer>,
    cancel: CancellationToken,
    permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    allow_http: bool,
) -> Result<()> {
    let connection_cancel = cancel.clone();
    let service = service_fn(move |request: Request<Incoming>| {
        let authorizer = authorizer.clone();
        let cancel = cancel.clone();
        let permit = permit.clone();
        async move {
            Ok::<_, Infallible>(
                proxy_request(request, authorizer, cancel, permit, allow_http).await,
            )
        }
    });
    tokio::select! {
        _ = connection_cancel.cancelled() => Ok(()),
        result = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new()).header_read_timeout(IO_TIMEOUT).max_buf_size(HTTP_BUFFER_SIZE)
            .serve_connection(TokioIo::new(stream), service).with_upgrades() => {
                result?;
                Ok(())
            }
    }
}

async fn proxy_request(
    mut request: Request<Incoming>,
    authorizer: Arc<dyn ProxyAuthorizer>,
    cancel: CancellationToken,
    permit: Arc<tokio::sync::OwnedSemaphorePermit>,
    allow_http: bool,
) -> Response<ProxyBody> {
    let host = if request.method() == Method::CONNECT {
        match connect_target(&request) {
            Ok(host) => host,
            Err(_) => return error_response(StatusCode::BAD_REQUEST),
        }
    } else {
        if !allow_http {
            return error_response(StatusCode::METHOD_NOT_ALLOWED);
        }
        match request.uri().host().map(canonical_egress_host).transpose() {
            Ok(Some(host)) => host,
            _ => return error_response(StatusCode::BAD_REQUEST),
        }
    };
    let (username, password) = match basic_credentials(request.headers()) {
        Ok(credentials) => credentials,
        Err(_) => return error_response(StatusCode::PROXY_AUTHENTICATION_REQUIRED),
    };
    let session = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        authorizer.authorize(&username, &password, &host),
    )
    .await
    {
        Ok(Ok(Some(session))) => session,
        Ok(Ok(None)) => return error_response(StatusCode::PROXY_AUTHENTICATION_REQUIRED),
        Ok(Err(_)) | Err(_) => return error_response(StatusCode::SERVICE_UNAVAILABLE),
    };
    let result = if request.method() == Method::CONNECT {
        connect(&mut request, session.state, session.tls, cancel, permit).await
    } else {
        forward_http(request, session.state).await
    };
    match result {
        Ok(response) => response,
        Err(error) => {
            tracing::debug!(%error, "explicit egress request failed");
            error_response(StatusCode::BAD_GATEWAY)
        }
    }
}

fn connect_target(request: &Request<Incoming>) -> Result<String> {
    let uri = request.uri();
    ensure!(
        uri.scheme().is_none() && uri.path().is_empty() && uri.query().is_none(),
        "CONNECT requires authority form"
    );
    let authority = uri.authority().context("CONNECT authority is required")?;
    ensure!(
        !authority.as_str().contains('@') && authority.port_u16() == Some(443),
        "CONNECT requires a host and port 443"
    );
    let host = canonical_egress_host(authority.host())?;
    ensure!(
        request.headers().get_all(HOST).iter().count() == 1,
        "exactly one Host header is required"
    );
    let header: hyper::http::uri::Authority = request
        .headers()
        .get(HOST)
        .context("Host header is required")?
        .to_str()?
        .parse()?;
    ensure!(
        !header.as_str().contains('@')
            && header.port_u16().is_none_or(|port| port == 443)
            && canonical_egress_host(header.host())? == host,
        "Host must match CONNECT authority",
    );
    ensure!(
        request.headers().get_all("content-length").iter().count() <= 1
            && request
                .headers()
                .get("content-length")
                .is_none_or(|length| length == "0")
            && !request.headers().contains_key("transfer-encoding"),
        "CONNECT body is not supported",
    );
    Ok(host)
}

fn basic_credentials(headers: &HeaderMap) -> Result<(String, String)> {
    ensure!(
        headers.get_all("proxy-authorization").iter().count() == 1,
        "exactly one Proxy-Authorization header is required"
    );
    let mut fields = headers
        .get("proxy-authorization")
        .context("Proxy-Authorization is required")?
        .to_str()?
        .split_whitespace();
    ensure!(
        fields
            .next()
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("Basic")),
        "Basic proxy authentication is required"
    );
    let encoded = fields.next().context("Basic credentials are required")?;
    ensure!(
        fields.next().is_none() && encoded.len() <= MAX_PROXY_PASSWORD_BYTES * 2,
        "invalid Basic credentials"
    );
    let decoded = base64::engine::general_purpose::STANDARD.decode(encoded)?;
    let decoded = std::str::from_utf8(&decoded)?;
    let (username, password) = decoded
        .split_once(':')
        .context("Basic credentials require username and password")?;
    ensure!(
        !username.is_empty()
            && username.bytes().all(|byte| byte.is_ascii_graphic())
            && !password.is_empty()
            && password.len() <= MAX_PROXY_PASSWORD_BYTES
            && password.bytes().all(|byte| byte.is_ascii_graphic()),
        "invalid Basic credentials",
    );
    Ok((username.to_owned(), password.to_owned()))
}

async fn forward_http(
    mut request: Request<Incoming>,
    state: Arc<State>,
) -> Result<Response<ProxyBody>> {
    ensure!(
        request.uri().scheme_str() == Some("http"),
        "proxy requires an HTTP URL"
    );
    let authority = request
        .uri()
        .authority()
        .context("missing request authority")?;
    ensure!(
        request.headers().get_all(HOST).iter().count() == 1
            && request
                .headers()
                .get(HOST)
                .context("missing Host")?
                .to_str()?
                == authority.as_str(),
        "URL and Host must match"
    );
    *request.uri_mut() = request
        .uri()
        .path_and_query()
        .context("missing path")?
        .as_str()
        .parse()?;
    Ok(state.forward(request, None).await?)
}

async fn connect(
    request: &mut Request<Incoming>,
    state: Arc<State>,
    tls: TlsAcceptor,
    cancel: CancellationToken,
    permit: Arc<tokio::sync::OwnedSemaphorePermit>,
) -> Result<Response<ProxyBody>> {
    let host = state.connect_host(
        request
            .uri()
            .authority()
            .context("CONNECT requires an authority")?
            .as_str(),
    )?;
    let intercept = state.hosts.contains(&host);
    let upstream = if intercept {
        None
    } else {
        let addresses = state.upstream.resolve(&host, 443).await?.addresses;
        Some(
            tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addresses.as_slice()))
                .await??,
        )
    };
    let upgrade = hyper::upgrade::on(request);
    tokio::spawn(async move {
        let _permit = permit;
        let result: Result<()> = tokio::select! {
            _ = cancel.cancelled() => Ok(()),
            result = async {
                let mut stream = TokioIo::new(tokio::time::timeout(IO_TIMEOUT, upgrade).await??);
                if let Some(mut upstream) = upstream {
                    tokio::io::copy_bidirectional(&mut stream, &mut upstream).await?;
                } else {
                    https_connection(stream, tls, state, Some(&host)).await?;
                }
                Ok(())
            } => result,
        };
        if let Err(error) = result {
            tracing::debug!(%error, "explicit egress tunnel closed");
        }
    });
    Ok(Response::new(
        Full::new(Bytes::new())
            .map_err(|never| -> ProxyError { match never {} })
            .boxed(),
    ))
}
