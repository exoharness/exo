use super::transport::{NetworkDns, SYNTHETIC_IP, dns_response, network_dns_response};
use super::*;
use crate::egress_credentials::PLACEHOLDER_PREFIX;
use crate::{CredentialInjectionLocation, CredentialNetworkPolicy};
use crate::{EgressCredentialBinding, SandboxNetworkPolicy};
use anyhow::bail;
use hickory_proto::op::{Message, ResponseCode};
use hickory_proto::rr::RecordType;
use hyper::header::{AUTHORIZATION, COOKIE};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;
use tokio::sync::RwLock;

#[path = "git_tests.rs"]
mod git;
#[path = "redirect_tests.rs"]
mod redirects;

const GIT_REFS_PATH: &str = "/authorized-repo.git/info/refs?service=git-upload-pack";
const GIT_RECEIVE_REFS_PATH: &str = "/authorized-repo.git/info/refs?service=git-receive-pack";
const GIT_UPLOAD_PACK_PATH: &str = "/authorized-repo.git/git-upload-pack";
const GIT_RECEIVE_PACK_PATH: &str = "/authorized-repo.git/git-receive-pack";
const GIT_AUTHORIZATION: &str = "Basic eC1hY2Nlc3MtdG9rZW46Y2FuYXJ5LXYx";

#[tokio::test]
async fn reloaded_tls_authority_preserves_trust() -> Result<()> {
    let original = TlsAuthority::new()?;
    let ca_pem = original.ca_pem().to_owned();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_slice(ca_pem.as_bytes())?)?;
    let private_key = original.private_key_der();
    drop(original);

    let other = TlsAuthority::new()?;
    assert!(TlsAuthority::from_parts(ca_pem.clone(), &other.private_key_der()).is_err());
    let restored = TlsAuthority::from_parts(ca_pem.clone(), &private_key)?;
    assert_eq!(restored.ca_pem(), ca_pem);
    let acceptor = restored.acceptor(vec!["example.test".into()])?;
    let connector = tokio_rustls::TlsConnector::from(Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    ));
    let (client, server) = tokio::io::duplex(4096);
    tokio::try_join!(
        connector.connect("example.test".try_into()?, client),
        acceptor.accept(server),
    )?;
    Ok(())
}

#[test]
fn reloaded_tls_authority_exports_only_the_validated_certificate() -> Result<()> {
    let original = TlsAuthority::new()?;
    let extra = TlsAuthority::new()?;
    let bundle = format!("{}{}", original.ca_pem(), extra.ca_pem());

    let restored = TlsAuthority::from_parts(bundle, &original.private_key_der())?;

    assert_eq!(restored.ca_pem(), original.ca_pem());
    Ok(())
}

impl EgressProxy {
    async fn shutdown(mut self) -> Result<()> {
        self.close();
        (&mut self.connection.task)
            .await
            .context("joining egress proxy")?;
        Ok(())
    }
}

#[derive(Clone)]
struct TestUpstream {
    address: SocketAddr,
    ca_pem: String,
}

#[async_trait]
impl UpstreamResolver for TestUpstream {
    async fn resolve(&self, _host: &str, _port: u16) -> Result<ResolvedUpstream> {
        Ok(ResolvedUpstream {
            addresses: vec![self.address],
            root_certificate: Some(reqwest::Certificate::from_pem(self.ca_pem.as_bytes())?),
        })
    }
}

struct TestResolver {
    value: RwLock<Option<String>>,
    uses: RwLock<Vec<(String, String, String)>>,
    rejection: Mutex<Option<String>>,
}

impl TestResolver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            value: RwLock::new(Some("canary-v1".to_string())),
            uses: RwLock::new(Vec::new()),
            rejection: Mutex::new(None),
        })
    }
}

#[async_trait]
impl EgressCredentialResolver for TestResolver {
    async fn resolve(
        &self,
        identity: &EgressIdentity,
        binding_name: &str,
        destination: &EgressDestination,
    ) -> Result<String, EgressError> {
        assert!(binding_name == "test-credential" && destination.port == 443);
        self.uses.write().await.push((
            identity.sandbox_id.clone(),
            match &identity.scope {
                crate::ResourceScope::Thread { thread_id, .. } => thread_id.to_string(),
                _ => panic!("expected thread identity"),
            },
            destination.host.clone(),
        ));
        if let Some(message) = self.rejection.lock().unwrap().clone() {
            return Err(EgressError::Rejected(message));
        }
        Ok(self
            .value
            .read()
            .await
            .clone()
            .context("credential removed")?)
    }

    async fn request_headers(
        &self,
        _identity: &EgressIdentity,
        _binding_name: &str,
        _destination: &EgressDestination,
    ) -> Result<HeaderMap, EgressError> {
        Ok(HeaderMap::from_iter([(
            hyper::header::HeaderName::from_static("x-account"),
            HeaderValue::from_static("trusted"),
        )]))
    }
}

struct GitResolver;

#[async_trait]
impl EgressCredentialResolver for GitResolver {
    async fn resolve(
        &self,
        _identity: &EgressIdentity,
        binding_name: &str,
        destination: &EgressDestination,
    ) -> Result<String, EgressError> {
        let authorized_path = (destination.method == Method::GET
            && (destination.path == GIT_REFS_PATH || destination.path == GIT_RECEIVE_REFS_PATH))
            || (destination.method == Method::POST
                && (destination.path == GIT_UPLOAD_PACK_PATH
                    || destination.path == GIT_RECEIVE_PACK_PATH));
        if !(binding_name == "test-credential"
            && destination.host == "api.test"
            && destination.port == 443
            && authorized_path)
        {
            return Err(anyhow!("git request is not authorized").into());
        }
        Ok("canary-v1".into())
    }
}

struct Upstream {
    connections: Arc<AtomicUsize>,
    config: TestUpstream,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Upstream {
    async fn start() -> Result<Self> {
        Self::start_with_git(None).await
    }

    async fn start_with_git(repository_root: Option<std::path::PathBuf>) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let (ca_pem, tls) = tls_configuration(vec![
            "api.test".into(),
            "public.test".into(),
            "api.github.com".into(),
        ])?;
        let config = TestUpstream {
            address: listener.local_addr()?,
            ca_pem,
        };
        let count = Arc::new(AtomicUsize::new(0));
        let connection_count = count.clone();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    incoming = listener.accept() => {
                        let Ok((stream, _)) = incoming else { break; };
                        connection_count.fetch_add(1, Ordering::SeqCst);
                        let tls = tls.clone();
                        let repository_root = repository_root.clone();
                        connections.spawn(async move {
                            let stream = tls.accept(stream).await?;
                            let repository_root = repository_root.as_deref();
                            let service = service_fn(move |request: Request<Incoming>| async move {
                                if let Some(root) = repository_root {
                                    return Ok::<_, Infallible>(git::respond(root, request).await.unwrap());
                                }
                                if request.uri().path().starts_with("/redirect/") || request.uri().path().starts_with("/download/") {
                                    return Ok::<_, Infallible>(redirects::respond(request).await);
                                }
                                if matches!(request.uri().path(), "/refresh" | "/reject" | "/forbidden") {
                                    let path = request.uri().path().to_owned();
                                    let valid = request.headers().get("authorization").and_then(|h| h.to_str().ok()) == Some("Bearer canary-v2");
                                    let session = request.headers().get("mcp-session-id").cloned();
                                    let body = request.into_body().collect().await.unwrap().to_bytes();
                                    let mut response = Response::new(Full::new(body).boxed());
                                    *response.status_mut() = if path == "/forbidden" { StatusCode::FORBIDDEN } else if path == "/reject" || !valid { StatusCode::UNAUTHORIZED } else { StatusCode::OK };
                                    if let Some(session) = session { response.headers_mut().insert("mcp-session-id", session); }
                                    return Ok::<_, Infallible>(response);
                                }
                                let authorization = request.headers().get("authorization")
                                    .or_else(|| request.headers().get("x-api-key"))
                                    .and_then(|h| h.to_str().ok());
                                let git_refs = request.method() == Method::GET
                                    && request.uri().path_and_query().is_some_and(|path| path.as_str() == GIT_REFS_PATH)
                                    && request.headers().get("git-protocol")
                                        .and_then(|h| h.to_str().ok()) == Some("version=2")
                                    && authorization == Some(GIT_AUTHORIZATION);
                                let git_upload_pack = request.method() == Method::POST
                                    && request.uri().path() == GIT_UPLOAD_PACK_PATH
                                    && request.headers().get("git-protocol")
                                        .and_then(|h| h.to_str().ok()) == Some("version=2")
                                    && authorization == Some(GIT_AUTHORIZATION);
                                let git_receive_pack = request.method() == Method::POST
                                    && request.uri().path() == GIT_RECEIVE_PACK_PATH
                                    && request.headers().get("git-protocol")
                                        .and_then(|h| h.to_str().ok()) == Some("version=2")
                                    && authorization == Some(GIT_AUTHORIZATION);
                                let git_receive_refs = request.method() == Method::GET
                                    && request.uri().path_and_query().is_some_and(|path| path.as_str() == GIT_RECEIVE_REFS_PATH)
                                    && request.headers().get("git-protocol")
                                        .and_then(|h| h.to_str().ok()) == Some("version=2")
                                    && authorization == Some(GIT_AUTHORIZATION);
                                let message = match authorization {
                                    Some("Bearer canary-v1") => "authenticated-v1",
                                    Some("canary-v1") => "raw-v1",
                                    Some("Token canary-v1; scope=read") => "token-v1",
                                    Some("Bearer canary-v2") => "authenticated-v2",
                                    None => "anonymous",
                                    _ => "bad-auth",
                                };
                                let body: BoxBody<Bytes, Infallible> = if git_refs {
                                    Full::new(Bytes::from_static(b"refs")).boxed()
                                } else if git_receive_refs {
                                    Full::new(Bytes::from_static(b"receive-refs")).boxed()
                                } else if git_upload_pack {
                                    use futures::StreamExt;
                                    let initial = futures::stream::once(async {
                                        Ok(Frame::data(Bytes::from_static(b"pack-1")))
                                    });
                                    let delayed = futures::stream::once(async {
                                        tokio::time::sleep(Duration::from_millis(25)).await;
                                        Ok(Frame::data(Bytes::from_static(b"pack-2")))
                                    });
                                    BodyExt::boxed(StreamBody::new(initial.chain(delayed)))
                                } else if git_receive_pack {
                                    Full::new(Bytes::from_static(b"receive-ok")).boxed()
                                } else if request.uri().path() == "/sse" {
                                    use futures::StreamExt;
                                    let initial = futures::stream::once(async { Ok(Frame::data(Bytes::from_static(b"first\n"))) });
                                    let delayed = futures::stream::once(async {
                                        tokio::time::sleep(IO_TIMEOUT + Duration::from_secs(1)).await;
                                        Ok(Frame::data(Bytes::from_static(b"last\n")))
                                    });
                                    BodyExt::boxed(StreamBody::new(initial.chain(delayed)))
                                } else {
                                    Full::new(Bytes::from_static(message.as_bytes())).boxed()
                                };
                                let mut response = Response::new(body);
                                if request.uri().path() == "/credentials" {
                                    for cookie in request.headers().get_all(COOKIE) {
                                        response.headers_mut().append("x-seen-cookie", cookie.clone());
                                    }
                                    response.headers_mut().append(SET_COOKIE, HeaderValue::from_static("session=new"));
                                    response.headers_mut().append(SET_COOKIE, HeaderValue::from_static("other=new"));
                                }
                                if request.uri().path() == "/hop" {
                                    response.headers_mut().insert("connection", HeaderValue::from_static("x-hop, , invalid token,"));
                                    response.headers_mut().insert("x-hop", HeaderValue::from_static("remove-me"));
                                }
                                if request.uri().path() == "/redirect" {
                                    *response.status_mut() = StatusCode::FOUND;
                                    response.headers_mut().insert("location", HeaderValue::from_static("https://public.test/auth"));
                                }
                                Ok::<_, Infallible>(response)
                            });
                            hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await?;
                            Ok::<_, anyhow::Error>(())
                        });
                    }
                    Some(result) = connections.join_next(), if !connections.is_empty() => {
                        if !matches!(result, Ok(Ok(()))) { eprintln!("test upstream connection closed"); }
                    }
                }
            }
        });
        Ok(Self {
            connections: count,
            config,
            task,
        })
    }

    async fn proxy(
        &self,
        host_ip: Ipv4Addr,
        sandbox_id: &str,
        resolver: Arc<dyn EgressCredentialResolver>,
    ) -> Result<EgressProxy> {
        self.proxy_with_policy(host_ip, sandbox_id, resolver, policy())
            .await
    }

    async fn proxy_with_policy(
        &self,
        host_ip: Ipv4Addr,
        sandbox_id: &str,
        resolver: Arc<dyn EgressCredentialResolver>,
        policy: EgressPolicy,
    ) -> Result<EgressProxy> {
        let transport = Arc::new(
            LocalEgressTransport::for_policy(
                &policy.networking,
                Some(crate::EgressListenConfig {
                    bind_address: host_ip,
                    advertised_address: host_ip,
                    http_port: 0,
                    https_port: 0,
                    dns_port: 0,
                }),
            )
            .await?,
        );
        let state = State::new(
            identity(sandbox_id),
            policy,
            Some(resolver),
            Arc::new(self.config.clone()),
        )?;
        EgressProxy::start_with_transport(transport, state, CancellationToken::new()).await
    }
}

struct ThreadResolver {
    credentials: HashMap<String, Vec<(EgressCredentialBinding, String)>>,
}

impl ThreadResolver {
    fn for_identity(
        &self,
        identity: &EgressIdentity,
    ) -> Result<&[(EgressCredentialBinding, String)]> {
        let crate::ResourceScope::Thread { thread_id, .. } = &identity.scope else {
            bail!("thread scope is required");
        };
        self.credentials
            .get(&thread_id.to_string())
            .map(Vec::as_slice)
            .context("thread is not authorized")
    }
}

#[async_trait]
impl EgressCredentialResolver for ThreadResolver {
    async fn resolve(
        &self,
        identity: &EgressIdentity,
        binding_name: &str,
        _destination: &EgressDestination,
    ) -> Result<String, EgressError> {
        Ok(self
            .for_identity(identity)?
            .iter()
            .find(|(binding, _)| binding.name == binding_name)
            .map(|(_, value)| value.clone())
            .context("binding is not selected for this thread")?)
    }
}

#[tokio::test]
async fn threads_select_different_bindings_and_resolve_the_same_name_independently() -> Result<()> {
    let binding = policy().credentials.remove(0);
    let extra = EgressCredentialBinding {
        name: "extra".into(),
        environment_variable: "EXTRA_API_KEY".into(),
        ..binding.clone()
    };
    let resolver = Arc::new(ThreadResolver {
        credentials: HashMap::from([
            (
                thread_id("one").to_string(),
                vec![(binding.clone(), "canary-v1".into())],
            ),
            (
                thread_id("two").to_string(),
                vec![(binding, "canary-v2".into()), (extra, "canary-v1".into())],
            ),
            (thread_id("empty").to_string(), vec![]),
        ]),
    });
    let upstream = Upstream::start().await?;
    for (id, expected) in [("one", "authenticated-v1"), ("two", "authenticated-v2")] {
        let mut policy = policy();
        policy.credentials = resolver
            .for_identity(&identity(id))?
            .iter()
            .map(|(binding, _)| binding.clone())
            .collect();
        let proxy = upstream
            .proxy_with_policy(host_ip()?, id, resolver.clone(), policy)
            .await?;
        proxy.bind_source(host_ip()?).await?;
        assert_eq!(
            proxy.environment().contains_key("EXTRA_API_KEY"),
            id == "two"
        );
        let client = client(&proxy)?;
        assert_eq!(
            client
                .get("https://api.test/auth")
                .header(
                    "authorization",
                    format!("Bearer {}", proxy.environment()["TEST_API_KEY"])
                )
                .send()
                .await?
                .text()
                .await?,
            expected
        );
        if id == "two" {
            assert_eq!(
                client
                    .get("https://api.test/auth")
                    .header("x-api-key", &proxy.environment()["EXTRA_API_KEY"])
                    .send()
                    .await?
                    .text()
                    .await?,
                "raw-v1"
            );
        }
        proxy.shutdown().await?;
    }
    let mut empty_policy = policy();
    empty_policy.credentials.clear();
    let empty = upstream
        .proxy_with_policy(host_ip()?, "empty", resolver.clone(), empty_policy)
        .await?;
    assert!(empty.environment().is_empty());
    empty.shutdown().await?;
    let unauthorized = upstream.proxy(host_ip()?, "unknown", resolver).await?;
    unauthorized.bind_source(host_ip()?).await?;
    assert_eq!(
        client(&unauthorized)?
            .get("https://api.test/auth")
            .header(
                "authorization",
                format!("Bearer {}", unauthorized.environment()["TEST_API_KEY"])
            )
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );
    unauthorized.shutdown().await?;
    Ok(())
}

fn thread_id(name: &str) -> crate::Uuid7 {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(name);
    crate::Uuid7(uuid::Uuid::from_bytes(digest[..16].try_into().unwrap()))
}

fn identity(sandbox_id: &str) -> EgressIdentity {
    EgressIdentity {
        sandbox_id: sandbox_id.into(),
        scope: crate::ResourceScope::Thread {
            agent_id: thread_id("agent"),
            thread_id: thread_id(sandbox_id),
        },
    }
}

fn policy() -> EgressPolicy {
    EgressPolicy {
        proxy_authorizes_https: false,
        allowed_tcp_ports: None,
        networking: SandboxNetworkPolicy::Limited {
            allowed_hosts: vec!["api.test".into(), "public.test".into()],
        },
        credentials: vec![EgressCredentialBinding {
            name: "test-credential".into(),
            environment_variable: "TEST_API_KEY".into(),
            networking: CredentialNetworkPolicy::Limited {
                allowed_hosts: vec!["api.test".into()],
            },
            injection_location: CredentialInjectionLocation { header: true },
        }],
    }
}

fn host_ip() -> Result<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 80))?;
    match socket.local_addr()?.ip() {
        IpAddr::V4(ip) => Ok(ip),
        _ => Err(anyhow!("test requires a local IPv4 address")),
    }
}

async fn bound_proxy(
    upstream: &Upstream,
    sandbox_id: &str,
    resolver: Arc<dyn EgressCredentialResolver>,
) -> Result<(EgressProxy, reqwest::Client)> {
    let proxy = upstream.proxy(host_ip()?, sandbox_id, resolver).await?;
    proxy.bind_source(host_ip()?).await?;
    let client = client(&proxy)?;
    Ok((proxy, client))
}

fn client(proxy: &EgressProxy) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .add_root_certificate(reqwest::Certificate::from_pem(proxy.ca_pem().as_bytes())?)
        .resolve("api.github.com", proxy.endpoints().https.into())
        .resolve("api.test", proxy.endpoints().https.into())
        .resolve("public.test", proxy.endpoints().https.into())
        .timeout(Duration::from_secs(10))
        .build()?)
}

#[tokio::test]
async fn proxy_enforces_request_body_limit() -> Result<()> {
    let limit = std::env::var("EXO_EGRESS_MAX_REQUEST_BODY_BYTES")
        .map_or(Ok(128_usize * 1024 * 1024), |value| value.parse())?;
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    *resolver.value.write().await = Some("canary-v2".into());
    let (proxy, client) = bound_proxy(&upstream, "large-upload", resolver).await?;
    for (size, expected) in [
        (limit, StatusCode::OK),
        (limit + 1, StatusCode::BAD_GATEWAY),
    ] {
        let chunk = Bytes::from(vec![b'x'; 1024 * 1024]);
        let chunks = futures::stream::iter((0..size.div_ceil(chunk.len())).map(move |index| {
            Ok::<_, std::io::Error>(chunk.slice(..(size - index * chunk.len()).min(chunk.len())))
        }));
        let response = client
            .post("https://api.test/refresh")
            .bearer_auth(&proxy.environment()["TEST_API_KEY"])
            .body(reqwest::Body::wrap_stream(chunks))
            .send()
            .await?;
        assert_eq!(response.status(), expected);
        let body = response.bytes().await?;
        if expected == StatusCode::OK {
            assert_eq!(body.len(), size);
            assert!(body.iter().all(|byte| *byte == b'x'));
        }
    }
    proxy.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn proxy_requires_a_bound_source_and_closes_on_shutdown() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let proxy = upstream.proxy(host_ip()?, "one", resolver.clone()).await?;
    let unbound_client = client(&proxy)?;
    assert!(
        unbound_client
            .get("https://api.test/auth")
            .send()
            .await
            .is_err()
    );
    proxy.bind_source(host_ip()?).await?;
    assert!(proxy.bind_source(host_ip()?).await.is_err());
    let proxy_client = client(&proxy)?;
    assert!(
        proxy_client
            .get("https://api.test/auth")
            .send()
            .await?
            .status()
            .is_success()
    );
    let ca_pem = proxy.ca_pem().to_owned();
    let mut download = proxy_client.get("https://api.test/sse").send().await?;
    assert_eq!(download.chunk().await?.unwrap(), "first\n");
    let mut package = proxy_client.get("https://public.test/sse").send().await?;
    assert_eq!(package.chunk().await?.unwrap(), "first\n");
    let resolver = TestResolver::new();
    let state = State::new(
        identity("one"),
        policy(),
        Some(resolver.clone()),
        Arc::new(upstream.config.clone()),
    )?;
    proxy.update(state, &policy()).await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), download.chunk())
            .await?
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), package.chunk())
            .await
            .is_err()
    );
    let mut download = proxy_client.get("https://api.test/sse").send().await?;
    assert_eq!(download.chunk().await?.unwrap(), "first\n");
    let mut overlap = policy();
    overlap.networking = SandboxNetworkPolicy::Limited {
        allowed_hosts: vec!["api.test".into(), "api.github.com".into()],
    };
    let state = State::new(
        identity("one"),
        overlap.clone(),
        Some(resolver.clone()),
        Arc::new(upstream.config.clone()),
    )?;
    proxy.update(state, &overlap).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), download.chunk())
            .await
            .is_err()
    );
    let mut next = policy();
    next.networking = SandboxNetworkPolicy::Limited {
        allowed_hosts: vec!["api.github.com".into()],
    };
    let state = State::new(
        identity("one"),
        next.clone(),
        Some(resolver),
        Arc::new(upstream.config.clone()),
    )?;
    proxy.update(state, &next).await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), download.chunk())
            .await?
            .is_err()
    );
    assert_eq!(proxy.ca_pem(), ca_pem);
    assert!(
        proxy_client
            .get("https://api.github.com/auth")
            .send()
            .await?
            .status()
            .is_success()
    );
    if let Ok(response) = proxy_client.get("https://api.test/auth").send().await {
        assert!(!response.status().is_success());
    }
    let dns = tokio::net::UdpSocket::bind((host_ip()?, 0)).await?;
    for (host, expected) in [
        ("api.test", ResponseCode::NXDomain),
        ("api.github.com", ResponseCode::NoError),
    ] {
        let mut query = Message::new();
        query.add_query(hickory_proto::op::Query::query(
            hickory_proto::rr::Name::from_ascii(host)?,
            RecordType::A,
        ));
        dns.send_to(&query.to_vec()?, proxy.endpoints().dns).await?;
        let mut buffer = [0; 4096];
        let count = tokio::time::timeout(Duration::from_secs(1), dns.recv(&mut buffer)).await??;
        assert_eq!(
            Message::from_vec(&buffer[..count])?.response_code(),
            expected
        );
    }
    proxy.shutdown().await?;
    assert!(
        proxy_client
            .get("https://api.test/auth")
            .send()
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn proxy_substitutes_placeholders_in_header_formats() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let (proxy, proxy_client) = bound_proxy(&upstream, "one", resolver.clone()).await?;
    let bearer = format!("Bearer {}", proxy.environment()["TEST_API_KEY"]);
    let response = proxy_client
        .get("https://api.test/auth")
        .header("authorization", &bearer)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await?, "authenticated-v1");
    assert_eq!(
        proxy_client
            .get("https://api.test/auth")
            .header("x-api-key", &proxy.environment()["TEST_API_KEY"])
            .send()
            .await?
            .text()
            .await?,
        "raw-v1"
    );
    for header in ["connection", "proxy-authorization"] {
        assert!(
            proxy_client
                .get("https://api.test/auth")
                .header(header, &bearer)
                .send()
                .await?
                .status()
                .is_server_error()
        );
    }
    assert_eq!(
        proxy_client
            .get("https://api.test/auth")
            .header("authorization", &proxy.environment()["TEST_API_KEY"])
            .send()
            .await?
            .text()
            .await?,
        "raw-v1"
    );
    assert_eq!(
        proxy_client
            .get("https://api.test/auth")
            .header(
                "authorization",
                format!("Token {}; scope=read", proxy.environment()["TEST_API_KEY"])
            )
            .send()
            .await?
            .text()
            .await?,
        "token-v1"
    );

    assert_eq!(
        proxy_client
            .get("https://public.test/auth")
            .send()
            .await?
            .text()
            .await?,
        "anonymous"
    );
    proxy.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn proxy_supports_git_smart_http() -> Result<()> {
    use futures::StreamExt;

    let upstream = Upstream::start().await?;
    let (proxy, proxy_client) = bound_proxy(&upstream, "git", Arc::new(GitResolver)).await?;
    let authorization = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!(
            "x-access-token:{}",
            proxy.environment()["TEST_API_KEY"]
        ))
    );

    let refs = proxy_client
        .get(format!("https://api.test{GIT_REFS_PATH}"))
        .header("authorization", &authorization)
        .header("git-protocol", "version=2")
        .send()
        .await?;
    assert_eq!(refs.status(), StatusCode::OK);
    assert_eq!(refs.text().await?, "refs");

    let mut pack = proxy_client
        .post(format!("https://api.test{GIT_UPLOAD_PACK_PATH}"))
        .header("authorization", &authorization)
        .header("git-protocol", "version=2")
        .body("request")
        .send()
        .await?
        .bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), pack.next())
        .await?
        .context("missing first pack chunk")?
        .context("reading first pack chunk")?;
    assert_eq!(first, Bytes::from_static(b"pack-1"));
    let second = tokio::time::timeout(Duration::from_secs(2), pack.next())
        .await?
        .context("missing second pack chunk")?
        .context("reading second pack chunk")?;
    assert_eq!(second, Bytes::from_static(b"pack-2"));
    assert!(pack.next().await.is_none());

    let receive_refs = proxy_client
        .get(format!("https://api.test{GIT_RECEIVE_REFS_PATH}"))
        .header("authorization", &authorization)
        .header("git-protocol", "version=2")
        .send()
        .await?;
    assert_eq!(receive_refs.status(), StatusCode::OK);
    assert_eq!(receive_refs.text().await?, "receive-refs");

    let receive = proxy_client
        .post(format!("https://api.test{GIT_RECEIVE_PACK_PATH}"))
        .header("authorization", &authorization)
        .header("git-protocol", "version=2")
        .body("request")
        .send()
        .await?;
    assert_eq!(receive.status(), StatusCode::OK);
    assert_eq!(receive.text().await?, "receive-ok");

    assert_eq!(
        proxy_client
            .get("https://api.test/ungranted-repo.git/info/refs?service=git-upload-pack")
            .header("authorization", &authorization)
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(
        proxy_client
            .post("https://api.test/ungranted-repo.git/git-receive-pack")
            .header("authorization", &authorization)
            .header("git-protocol", "version=2")
            .body("request")
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );

    proxy.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn proxy_strips_foreign_credentials_on_credential_hosts() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let (proxy, client) = bound_proxy(&upstream, "one", resolver.clone()).await?;
    let url = "https://api.test/credentials";

    for request in [
        client.get(url).bearer_auth("foreign"),
        client
            .get(url)
            .basic_auth("x-access-token", Some("foreign")),
        client
            .get(url)
            .bearer_auth("foreign")
            .header(AUTHORIZATION, "Bearer another-foreign"),
    ] {
        let response = request
            .header(COOKIE, "session=guest")
            .header(COOKIE, "other=guest")
            .send()
            .await?
            .error_for_status()?;
        assert!(!response.headers().contains_key("x-seen-cookie"));
        assert!(!response.headers().contains_key(SET_COOKIE));
        assert_eq!(response.text().await?, "anonymous");
    }
    assert!(resolver.uses.read().await.is_empty());

    let response = client
        .get(url)
        .bearer_auth(&proxy.environment()["TEST_API_KEY"])
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(response.text().await?, "authenticated-v1");
    assert_eq!(resolver.uses.read().await.len(), 1);

    let response = client
        .get("https://public.test/credentials")
        .bearer_auth("foreign")
        .header(COOKIE, "session=guest")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(response.headers()["x-seen-cookie"], "session=guest");
    assert_eq!(
        response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .collect::<Vec<_>>(),
        ["session=new", "other=new"]
    );
    assert_eq!(response.text().await?, "bad-auth");
    assert_eq!(resolver.uses.read().await.len(), 1);
    proxy.shutdown().await
}

#[tokio::test]
async fn proxy_resolves_current_credentials_for_each_request() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let (proxy, proxy_client) = bound_proxy(&upstream, "one", resolver.clone()).await?;
    let bearer = format!("Bearer {}", proxy.environment()["TEST_API_KEY"]);
    *resolver.value.write().await = Some("canary-v2".into());
    assert_eq!(
        proxy_client
            .get("https://api.test/auth")
            .header("authorization", &bearer)
            .send()
            .await?
            .text()
            .await?,
        "authenticated-v2"
    );
    *resolver.value.write().await = None;
    let unavailable = proxy_client
        .get("https://api.test/auth")
        .header("authorization", &bearer)
        .send()
        .await?;
    assert_eq!(unavailable.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        unavailable.text().await?,
        "egress request denied or upstream unavailable\n"
    );
    *resolver.rejection.lock().unwrap() = Some("Request rejected.".into());
    let connections = upstream.connections.load(Ordering::SeqCst);
    let rejected = proxy_client
        .get("https://api.test/auth")
        .header("authorization", &bearer)
        .send()
        .await?;
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        rejected.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(rejected.text().await?, "Request rejected.\n");
    assert_eq!(upstream.connections.load(Ordering::SeqCst), connections);
    assert!(
        resolver
            .uses
            .read()
            .await
            .iter()
            .all(|(sandbox, thread, host)| sandbox == "one"
                && thread == &thread_id("one").to_string()
                && host == "api.test")
    );
    proxy.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn proxy_rejects_cleartext_wrong_destinations_and_other_sandboxes() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let (proxy, proxy_client) = bound_proxy(&upstream, "one", resolver.clone()).await?;
    let bearer = format!("Bearer {}", proxy.environment()["TEST_API_KEY"]);
    let cleartext = reqwest::Client::builder()
        .no_proxy()
        .resolve("api.test", proxy.endpoints().http.into())
        .timeout(Duration::from_secs(5))
        .build()?;
    assert!(
        cleartext
            .get("http://api.test/auth")
            .header("authorization", &bearer)
            .send()
            .await?
            .status()
            .is_server_error()
    );
    assert!(
        cleartext
            .get("http://api.test/auth")
            .basic_auth("x-access-token", Some(&proxy.environment()["TEST_API_KEY"]))
            .send()
            .await?
            .status()
            .is_server_error()
    );
    assert!(
        proxy_client
            .get("https://public.test/auth")
            .header("authorization", &bearer)
            .send()
            .await?
            .status()
            .is_server_error()
    );
    assert!(
        proxy_client
            .get("https://api.test/auth")
            .header(HOST, "public.test")
            .header("authorization", &bearer)
            .send()
            .await?
            .status()
            .is_server_error()
    );
    assert!(resolver.uses.read().await.is_empty());
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    let redirect = proxy_client
        .get("https://api.test/redirect")
        .header("authorization", &bearer)
        .send()
        .await?;
    assert_eq!(redirect.status(), StatusCode::FOUND);
    let other = upstream.proxy(host_ip()?, "two", resolver.clone()).await?;
    other.bind_source(host_ip()?).await?;
    assert!(
        client(&other)?
            .get("https://api.test/auth")
            .header("authorization", &bearer)
            .send()
            .await?
            .status()
            .is_server_error()
    );
    proxy.shutdown().await?;
    other.shutdown().await?;
    Ok(())
}

struct RequireBody;

impl EgressRequestValidator for RequireBody {
    fn validate_request(
        &self,
        destination: &EgressDestination,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<(), EgressError> {
        assert_eq!(destination.method, Method::POST);
        assert_eq!(destination.path, "/auth");
        assert_eq!(headers["content-type"], "text/plain");
        if body != b"allowed" {
            return Err(EgressError::Rejected("request body rejected".into()));
        }
        Ok(())
    }
}

// Ensures the CONNECT proxy validates the parsed body before credential lookup and forwarding.
#[tokio::test]
async fn connect_proxy_validates_request_body_before_resolving_credentials() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let (ca_pem, tls) = tls_configuration(vec!["api.test".into()])?;
    let placeholder = format!("{PLACEHOLDER_PREFIX}0123456789abcdef0123456789abcdef");
    let mut session = ProxySession::new_with_policies(
        identity("validate"),
        policy(),
        Some(resolver.clone()),
        tls,
        &HashMap::from([("TEST_API_KEY".into(), placeholder.clone())]),
        None,
        Some(Arc::new(RequireBody)),
    )?;
    Arc::get_mut(&mut session.state).unwrap().upstream = Arc::new(upstream.config.clone());
    let authorizer = Arc::new(TestProxyAuthorizer {
        sessions: HashMap::from([("password".into(), session)]),
        ca_pem: ca_pem.clone(),
        calls: AtomicUsize::new(0),
    });
    let cancel = CancellationToken::new();
    let task = tokio::spawn(serve_connect_proxy(listener, authorizer, cancel.clone()));
    let client = reqwest::Client::builder()
        .proxy(
            reqwest::Proxy::https(format!("http://{address}"))?.basic_auth("sandbox", "password"),
        )
        .add_root_certificate(reqwest::Certificate::from_pem(ca_pem.as_bytes())?)
        .timeout(Duration::from_secs(10))
        .build()?;

    let request = || {
        client
            .post("https://api.test/auth")
            .header("content-type", "text/plain")
    };
    for request in [request(), request().bearer_auth(&placeholder)] {
        let response = request.body("blocked").send().await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.text().await?, "request body rejected\n");
    }
    assert!(resolver.uses.read().await.is_empty());
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);

    let response = request()
        .bearer_auth(&placeholder)
        .body("allowed")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await?, "authenticated-v1");
    assert_eq!(resolver.uses.read().await.len(), 1);
    cancel.cancel();
    task.await??;
    Ok(())
}

#[tokio::test]
async fn connect_stream_uses_supplied_placeholder_and_checks_both_hosts() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let placeholder = "exo_egress_0123456789abcdef0123456789abcdef";
    let placeholders = HashMap::from([("TEST_API_KEY".into(), placeholder.into())]);
    let listener = Arc::new(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let (ca_pem, tls) = tls_configuration(vec!["api.test".into(), "public.test".into()])?;

    for (connect_host, request_host, expected_status) in [
        ("api.test", "api.test", Some(StatusCode::OK)),
        ("api.test", "public.test", Some(StatusCode::BAD_GATEWAY)),
        ("public.test", "api.test", None),
    ] {
        let state = Arc::new(State::new_with_placeholders(
            identity("connect"),
            policy(),
            Some(resolver.clone()),
            Arc::new(upstream.config.clone()),
            Some(&placeholders),
            None,
        )?);
        let accept = listener.clone();
        let tls = tls.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = accept.accept().await?;
            https_connection(stream, tls, state, Some(connect_host)).await
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(reqwest::Certificate::from_pem(ca_pem.as_bytes())?)
            .resolve("api.test", listener.local_addr()?)
            .build()?;
        let response = client
            .get("https://api.test/auth")
            .header(HOST, request_host)
            .header("connection", "close")
            .header("authorization", format!("Bearer {placeholder}"))
            .send()
            .await;
        if let Some(status) = expected_status {
            let response = response?;
            assert_eq!(response.status(), status);
            if status == StatusCode::OK {
                assert_eq!(response.text().await?, "authenticated-v1");
            }
            drop(client);
            server.await??;
        } else {
            assert!(response.is_err());
            assert!(server.await?.is_err());
        }
    }
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 1);
    assert_eq!(resolver.uses.read().await.len(), 1);
    let mut no_credentials = policy();
    no_credentials.credentials.clear();
    for authority in ["blocked.test:443", "api.test:80"] {
        let (stream, _) = tokio::io::duplex(1);
        assert!(
            serve_https_connect(
                stream,
                authority,
                tls.clone(),
                identity("connect"),
                no_credentials.clone(),
                None,
                &HashMap::new(),
            )
            .await
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn rejects_unsafe_policy_and_addresses() {
    for host in [
        "*",
        "*.example.com",
        "127.0.0.1",
        "::1",
        "example.com:443",
        "example.com/",
        "a..com",
        "-a.com",
        "example.com.",
    ] {
        assert!(canonical_egress_host(host).is_err(), "{host}");
    }
    for ip in [
        "127.0.0.1",
        "10.0.0.1",
        "169.254.169.254",
        "100.100.100.200",
        "192.168.5.15",
        "198.19.0.1",
        "224.0.0.1",
        "::1",
        "::ffff:8.8.8.8",
        "2001:4860:4860::8888",
    ] {
        assert!(!public_ipv4(ip.parse().unwrap()), "{ip}");
    }
    assert!(public_ipv4("8.8.8.8".parse().unwrap()));
    assert!(public_ipv4("192.0.1.1".parse().unwrap()));
    let mut config = policy();
    config.credentials[0].networking = CredentialNetworkPolicy::Limited {
        allowed_hosts: vec!["blocked.test".into()],
    };
    let state = State::new(
        identity("one"),
        config,
        Some(TestResolver::new()),
        Arc::new(PublicUpstreamResolver),
    )
    .unwrap();
    assert!(!state.hosts.contains("blocked.test"));
    assert!(!state.bindings[0].permits_header(&EgressDestination {
        host: "api.test".into(),
        port: 443,
        path: "/auth".into(),
        method: Method::GET
    }));
}

#[test]
fn credential_networking_is_independent_of_environment_networking() -> Result<()> {
    let mut config = policy();
    let state = State::new(
        identity("one"),
        config.clone(),
        Some(TestResolver::new()),
        Arc::new(PublicUpstreamResolver),
    )?;
    assert!(state.hosts.contains("public.test"));
    assert!(!state.hosts.contains("blocked.test"));
    assert!(state.bindings[0].permits_header(&EgressDestination {
        host: "api.test".into(),
        port: 443,
        path: "/auth".into(),
        method: Method::GET
    }));
    assert!(!state.bindings[0].permits_header(&EgressDestination {
        host: "public.test".into(),
        port: 443,
        path: "/auth".into(),
        method: Method::GET
    }));
    assert!(!state.bindings[0].permits_header(&EgressDestination {
        host: "blocked.test".into(),
        port: 443,
        path: "/auth".into(),
        method: Method::GET
    }));
    config.credentials[0].injection_location.header = false;
    let state = State::new(
        identity("one"),
        config.clone(),
        Some(TestResolver::new()),
        Arc::new(PublicUpstreamResolver),
    )?;
    assert!(!state.bindings[0].permits_header(&EgressDestination {
        host: "api.test".into(),
        port: 443,
        path: "/auth".into(),
        method: Method::GET
    }));
    assert!(
        serde_json::from_str::<CredentialInjectionLocation>(r#"{"header": true, "body": true}"#)
            .is_err()
    );
    let mut config = policy();
    config.networking = SandboxNetworkPolicy::Unrestricted;
    let state = State::new(
        identity("one"),
        config,
        Some(TestResolver::new()),
        Arc::new(PublicUpstreamResolver),
    )?;
    assert!(state.network.unrestricted());
    assert!(state.hosts.contains("api.test"));
    assert!(!state.hosts.contains("public.test"));
    assert!(!state.bindings[0].permits_header(&EgressDestination {
        host: "public.test".into(),
        port: 443,
        path: "/auth".into(),
        method: Method::GET
    }));
    Ok(())
}

#[test]
fn empty_credential_allowlist_does_not_inherit_sandbox_hosts() -> Result<()> {
    let mut config = policy();
    config.credentials[0].networking = CredentialNetworkPolicy::Limited {
        allowed_hosts: vec![],
    };
    let state = State::new(
        identity("one"),
        config,
        Some(TestResolver::new()),
        Arc::new(PublicUpstreamResolver),
    )?;
    assert!(state.hosts.contains("api.test"));
    assert!(state.hosts.contains("public.test"));
    assert!(!state.bindings[0].permits_header(&EgressDestination {
        host: "api.test".into(),
        port: 443,
        path: "/auth".into(),
        method: Method::GET
    }));
    assert!(!state.bindings[0].permits_header(&EgressDestination {
        host: "public.test".into(),
        port: 443,
        path: "/auth".into(),
        method: Method::GET
    }));
    Ok(())
}

// With `proxy_authorizes_https`, DNS answers a name outside the policy with the proxy's address
// and never looks it up, so the firewall doesn't open to the name's real addresses. Without it, the
// name doesn't exist.
#[tokio::test]
async fn dns_answers_any_name_only_when_the_proxy_authorizes_https() -> Result<()> {
    use hickory_proto::op::Query;
    use hickory_proto::rr::{Name, RData};
    struct NoLookups;
    #[async_trait::async_trait]
    impl NetworkDns for NoLookups {
        async fn resolve(&self, _source: Ipv4Addr, host: &str) -> Result<Vec<Ipv4Addr>> {
            bail!("looked up {host}")
        }
    }
    let hosts = HashSet::from(["api.test".to_owned()]);
    let mut query = Message::new();
    query.set_id(7).add_query(Query::query(
        Name::from_ascii("routed.test")?,
        RecordType::A,
    ));
    for any_name in [false, true] {
        let response = Message::from_vec(
            &network_dns_response(
                Some(&hosts),
                any_name,
                Some(&NoLookups),
                Ipv4Addr::LOCALHOST.into(),
                &query.to_vec()?,
            )
            .await?,
        )?;
        let answers = response
            .answers()
            .iter()
            .map(|record| record.data().clone())
            .collect::<Vec<_>>();
        if any_name {
            assert_eq!(answers, [RData::A(SYNTHETIC_IP.into())]);
        } else {
            assert_eq!(response.response_code(), ResponseCode::NXDomain);
            assert!(answers.is_empty());
        }
    }
    Ok(())
}

#[test]
fn dns_only_answers_exact_allowed_names() -> Result<()> {
    use hickory_proto::op::Query;
    use hickory_proto::rr::Name;
    let state = State::new(
        identity("one"),
        policy(),
        Some(TestResolver::new()),
        Arc::new(PublicUpstreamResolver),
    )?;
    for (host, kind, allowed) in [
        ("api.test", RecordType::A, true),
        ("api.test", RecordType::AAAA, true),
        ("api.test", RecordType::TXT, true),
        ("api.test", RecordType::HTTPS, true),
        ("leak.api.test", RecordType::A, false),
        ("blocked.test", RecordType::A, false),
    ] {
        let mut query = Message::new();
        query
            .set_id(123)
            .add_query(Query::query(Name::from_ascii(host)?, kind));
        let response = Message::from_vec(&dns_response(Some(&state.hosts), &query.to_vec()?)?)?;
        assert_eq!(response.id(), 123);
        assert_eq!(
            response.response_code(),
            if allowed {
                ResponseCode::NoError
            } else {
                ResponseCode::NXDomain
            }
        );
        assert_eq!(
            response.answers().len(),
            usize::from(allowed && kind == RecordType::A)
        );
    }
    Ok(())
}

#[cfg(feature = "firecracker")]
async fn guest(
    handle: &Arc<dyn crate::ManagedSandboxHandle>,
    proxy: &EgressProxy,
    script: &str,
) -> Result<String> {
    let mut env = proxy.environment().clone();
    env.insert("EGRESS_CA".into(), proxy.ca_pem().into());
    let output = handle
        .exec(&crate::SandboxCommand {
            argv: vec!["python3".into(), "-c".into(), script.into()],
            env,
            display_argv: None,
            cwd: None,
            timeout: Some(Duration::from_secs(45)),
        })
        .await?;
    ensure!(
        output.ok,
        "guest check failed: {} {}",
        output.stdout,
        output.stderr
    );
    Ok(output.stdout)
}

#[cfg(feature = "firecracker")]
#[tokio::test]
#[ignore = "requires root, Linux/KVM, and the Exo Firecracker artifact bundle"]
async fn firecracker_transparent_egress_live() -> Result<()> {
    use crate::{
        FirecrackerConfig, FirecrackerSandboxBackend, ManagedSandboxBackend,
        SandboxLifecycleConfig, SandboxRequest, SandboxResourceShape, SandboxSpec,
    };
    let state_root = crate::live_test_directory("eg-")?;
    let config = FirecrackerConfig {
        state_root: state_root.path().join("state"),
        allowed_egress_cidrs: vec!["0.0.0.0/0".parse()?],
        ..crate::live_test_config()
    };
    let image = config.allowed_local_images[0].display().to_string();
    let backend = FirecrackerSandboxBackend::new(config).await?;
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let proxy = upstream
        .proxy(host_ip()?, "live-one", resolver.clone())
        .await?;
    let other = upstream
        .proxy(host_ip()?, "live-two", resolver.clone())
        .await?;
    let request = |id: &str| SandboxRequest {
        policy: policy(),
        sandbox_id: id.into(),
        scope: crate::ResourceScope::Global,
        provider_state: None,
        spec: SandboxSpec {
            tcp_ports: vec![],
            image: image.clone(),
            resources: SandboxResourceShape::new(1, 512),
            mounts: vec![],
            durable_file_systems: vec![],
            default_workdir: "/home/exo/workspace".into(),
        },
        lifecycle: SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(300)),
        },
    };
    let one_request = request("egress-live-one");
    let two_request = request("egress-live-two");
    let result: Result<()> = async {
        let one = backend.acquire_request(crate::FirecrackerRequest {
            sandbox: one_request.clone(),
            egress_proxy: Some(proxy.endpoints()),
        }).await?;
        let one_source = backend.egress_source(one.as_ref()).await?.context("missing VM egress address")?;
        let two = backend.acquire_request(crate::FirecrackerRequest {
            sandbox: two_request.clone(),
            egress_proxy: Some(other.endpoints()),
        }).await?;
        let two_source = backend.egress_source(two.as_ref()).await?.context("missing VM egress address")?;
        proxy.bind_source(one_source).await?;
        other.bind_source(two_source).await?;
        let setup = r#"
import os, ssl, urllib.request, urllib.error, socket
assert os.environ['TEST_API_KEY'].startswith('exo_egress_')
assert 'canary-v1' not in str(os.environ)
assert 'canary-v2' not in str(os.environ)
ctx = ssl.create_default_context(cadata=os.environ['EGRESS_CA'])
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=ctx))
def get(host='api.test', token=True, header_host=None):
    headers = {'Authorization': 'Bearer ' + os.environ['TEST_API_KEY']} if token else {}
    if header_host: headers['Host'] = header_host
    try:
        with opener.open(urllib.request.Request('https://' + host + '/auth', headers=headers), timeout=5) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()
"#;
        let checks = format!("{setup}\n{}", r#"
assert get() == (200, 'authenticated-v1')
import subprocess, tempfile
with tempfile.NamedTemporaryFile(mode='w') as ca:
    ca.write(os.environ['EGRESS_CA'])
    ca.flush()
    result = subprocess.run(['curl', '--noproxy', '*', '--cacert', ca.name, '--max-time', '5', '-sS', '-H', 'Authorization: Bearer ' + os.environ['TEST_API_KEY'], 'https://api.test/auth'], check=True, capture_output=True, text=True)
    assert result.stdout == 'authenticated-v1'
assert get('public.test', False) == (200, 'anonymous')
assert get('public.test')[0] == 502
assert get(header_host='public.test')[0] == 502
try:
    socket.getaddrinfo('blocked.test', 443)
    raise AssertionError('blocked DNS resolved')
except socket.gaierror:
    pass
for address in [('1.1.1.1', 22), ('169.254.169.254', 22)]:
    try:
        socket.create_connection(address, timeout=2)
        raise AssertionError('direct egress succeeded')
    except OSError:
        pass
try:
    opener.open('https://1.1.1.1/', timeout=3)
    raise AssertionError('direct IP HTTPS succeeded')
except (urllib.error.URLError, OSError):
    pass
print('PASS transparent Python and curl HTTPS, anonymous host, wrong host/SNI, DNS, direct TCP/IP, no real credentials in guest')
"#);
        println!("{}", guest(&one, &proxy, &checks).await?);
        *resolver.value.write().await = Some("canary-v2".into());
        println!("{}", guest(&one, &proxy, &format!("{setup}\nassert get() == (200, 'authenticated-v2')\nprint('PASS rotation')")).await?);
        let stolen = proxy.environment()["TEST_API_KEY"].clone();
        let script = format!("{setup}\nos.environ['TEST_API_KEY'] = '{stolen}'\nassert get()[0] == 502\nprint('PASS cross-sandbox placeholder isolation')");
        println!("{}", guest(&two, &other, &script).await?);
        let attack = format!("{setup}\nimport socket\ntry:\n socket.create_connection(('{host}', {port}), timeout=2)\n raise AssertionError('another sandbox proxy is reachable')\nexcept OSError:\n pass\nprint('PASS cross-sandbox listener isolation')", host=proxy.endpoints().https.ip(), port=proxy.endpoints().https.port());
        println!("{}", guest(&two, &other, &attack).await?);
        *resolver.value.write().await = None;
        println!("{}", guest(&one, &proxy, &format!("{setup}\nassert get()[0] == 502\nprint('PASS removal')")).await?);
        proxy.connection.cancel.cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stopped = format!("{setup}\ntry:\n get()\n raise AssertionError('stopped proxy still permits requests')\nexcept (urllib.error.URLError, OSError):\n pass\nprint('PASS proxy failure blocks egress')");
        println!("{}", guest(&one, &proxy, &stopped).await?);
        Ok(())
    }.await;
    let one_cleanup = backend.terminate(one_request).await;
    let two_cleanup = backend.terminate(two_request).await;
    proxy.shutdown().await?;
    other.shutdown().await?;
    one_cleanup?;
    two_cleanup?;
    result
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "firecracker"))]
#[tokio::test]
#[ignore = "requires Firecracker artifacts"]
async fn managed_firecracker_egress_live() -> Result<()> {
    managed_firecracker_egress(false).await
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "firecracker"))]
#[tokio::test]
#[ignore = "requires Firecracker artifacts"]
async fn managed_firecracker_unrestricted_egress_live() -> Result<()> {
    managed_firecracker_egress(true).await
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "firecracker"))]
async fn managed_firecracker_egress(unrestricted: bool) -> Result<()> {
    use crate::{
        ManagedSandboxBackend, ResourceScope, SandboxCommand, SandboxLifecycleConfig,
        SandboxRequest, SandboxResourceShape, SandboxSpec,
    };
    use tokio_util::compat::FuturesAsyncReadCompatExt;
    let mut config = crate::live_test_config();
    let state_root = crate::live_test_directory("eg-")?;
    config.state_root = state_root.path().join("state");
    config.allowed_egress_cidrs = vec!["0.0.0.0/0".parse()?];
    let image = config.allowed_local_images[0].display().to_string();
    let raw = crate::FirecrackerSandboxBackend::new(config).await?;
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let make_backend = || {
        raw.clone()
            .with_egress(Some(resolver.clone()), Arc::new(upstream.config.clone()))
    };
    let backend = make_backend();
    // The backend resolves names with public DNS before it lets the proxy answer.
    let mut network_policy = policy();
    network_policy.networking = SandboxNetworkPolicy::Limited {
        allowed_hosts: vec!["api.github.com".into()],
    };
    network_policy.credentials[0].networking = CredentialNetworkPolicy::Limited {
        allowed_hosts: vec!["api.github.com".into()],
    };
    if unrestricted {
        network_policy.networking = SandboxNetworkPolicy::Unrestricted;
    }
    let request = SandboxRequest {
        policy: network_policy,
        sandbox_id: "managed-egress-live".into(),
        scope: ResourceScope::Thread {
            agent_id: crate::Uuid7::now(),
            thread_id: crate::Uuid7::now(),
        },
        provider_state: None,
        spec: SandboxSpec {
            tcp_ports: vec![],
            image: image.clone(),
            resources: SandboxResourceShape::new(1, 512),
            mounts: vec![],
            durable_file_systems: vec![],
            default_workdir: "/home/exo/workspace".into(),
        },
        lifecycle: SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(300)),
        },
    };
    let command = |script: String| SandboxCommand {
        argv: vec!["python3".into(), "-c".into(), script],
        env: HashMap::from([
            ("TEST_API_KEY".into(), "must-be-overridden".into()),
            ("UNRESTRICTED".into(), unrestricted.to_string()),
        ]),
        display_argv: None,
        cwd: None,
        timeout: Some(Duration::from_secs(30)),
    };
    let setup = r#"
import os, ssl, urllib.request, urllib.error, socket, pathlib, subprocess
assert os.environ['TEST_API_KEY'].startswith('exo_egress_')
assert 'canary-v1' not in str(os.environ)
assert 'canary-v2' not in str(os.environ)
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
def get(token=None):
    headers = {'Authorization': 'Bearer ' + (token or os.environ['TEST_API_KEY'])}
    try:
        with opener.open(urllib.request.Request('https://api.github.com/auth', headers=headers), timeout=5) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()
"#;
    let run = |extra: &str| command(format!("{setup}\n{extra}"));
    let result: Result<()> = async {
        let handle = backend.acquire(request.clone()).await?;
        let id = handle.id().to_owned();
        let check = handle.exec(&run(r#"
assert get() == (200, 'authenticated-v1')
result = subprocess.run(['curl', '--noproxy', '*', '--max-time', '5', '-sS', '-H', 'Authorization: Bearer ' + os.environ['TEST_API_KEY'], 'https://api.github.com/auth'], capture_output=True, text=True, check=True)
assert result.stdout == 'authenticated-v1'
pathlib.Path('egress-retained').write_text('keep this')
pathlib.Path('old-placeholder').write_text(os.environ['TEST_API_KEY'])
if os.environ['UNRESTRICTED'] == 'true':
    assert socket.getaddrinfo('example.com', 443)
else:
    try:
        socket.getaddrinfo('example.com', 443)
        raise AssertionError('blocked DNS resolved')
    except socket.gaierror:
        pass
try:
    socket.create_connection(('1.1.1.1', 22), timeout=2)
    raise AssertionError('direct egress succeeded')
except OSError:
    pass
print('PASS automatic placeholders, Python and curl trust, native transport, DNS policy and direct egress denial')
"#)).await?;
        ensure!(check.ok, "managed check failed: {}", check.stderr);
        println!("{}", check.stdout);
        let process = handle.start_process(&command("import urllib.request; r = urllib.request.build_opener(urllib.request.ProxyHandler({})).open('https://api.github.com/sse'); print(r.readline().decode().strip(), flush=True); r.read()".into())).await?;
        let mut output = tokio::io::BufReader::new(process.stdout.compat());
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut output, &mut line).await?;
        ensure!(line == "first\n", "stream did not start: {line:?}");
        let mut changed = request.clone();
        changed.policy.networking = SandboxNetworkPolicy::Limited { allowed_hosts: vec!["api.github.com".into()] };
        ensure!(backend.acquire(changed.clone()).await?.id() == id, "policy update replaced VM");
        line.clear();
        ensure!(tokio::time::timeout(Duration::from_millis(50), tokio::io::AsyncBufReadExt::read_line(&mut output, &mut line)).await.is_err(), "overlapping download was interrupted");
        changed.policy.networking = SandboxNetworkPolicy::Limited { allowed_hosts: vec!["github.com".into()] };
        backend.acquire(changed).await?;
        ensure!(tokio::time::timeout(Duration::from_secs(5), process.wait).await?? != 0, "removed host download continued");
        backend.acquire(request.clone()).await?;
        println!("PASS overlapping policy retains download; removed host closes it on the same VM");
        *resolver.value.write().await = Some("canary-v2".into());
        let check = handle.exec(&run("assert get() == (200, 'authenticated-v2')\nprint('PASS rotation')")).await?;
        ensure!(check.ok, "rotation failed: {}", check.stderr);
        println!("{}", check.stdout);
        let reused = backend.acquire(request.clone()).await?;
        assert_eq!(reused.id(), id);
        let old_ca = handle.exec(&command("import os; print(os.environ['SSL_CERT_FILE'])".into())).await?.stdout;
        backend.shutdown_egress();
        let replacement = make_backend();
        let new_handle = replacement.acquire(request.clone()).await?;
        assert_eq!(new_handle.id(), id);
        let check = new_handle.exec(&run(r#"
assert pathlib.Path('egress-retained').read_text() == 'keep this'
assert get() == (200, 'authenticated-v2')
assert get(pathlib.Path('old-placeholder').read_text())[0] == 502
print('PASS reconnect retains VM files and rejects the previous placeholder')
"#)).await?;
        ensure!(check.ok, "reconnect failed: {}", check.stderr);
        println!("{}", check.stdout);
        let new_ca = new_handle.exec(&command("import os; print(os.environ['SSL_CERT_FILE'])".into())).await?.stdout;
        assert_ne!(new_ca, old_ca);
        let process = new_handle.start_process(&run("assert get() == (200, 'authenticated-v2')\nprint('PASS managed process environment')")).await?;
        let mut stdout = process.stdout.compat();
        let mut stderr = process.stderr.compat();
        let mut out = String::new();
        let mut err = String::new();
        let (exit, stdout_result, stderr_result) = tokio::join!(process.wait, tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut out), tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut err));
        let exit = exit?;
        stdout_result?;
        stderr_result?;
        ensure!(exit == 0, "managed process failed: {err}");
        println!("{out}");
        *resolver.value.write().await = None;
        let check = new_handle.exec(&run("assert get()[0] == 502\nprint('PASS revocation')")).await?;
        ensure!(check.ok, "revocation failed: {}", check.stderr);
        println!("{}", check.stdout);
        *resolver.value.write().await = Some("canary-v2".into());
        let snapshot = replacement.suspend(request.clone(), crate::SnapshotKind::Filesystem).await?;
        let mut restored_request = request.clone();
        restored_request.policy.networking = SandboxNetworkPolicy::Limited { allowed_hosts: vec!["api.github.com".into()] };
        let restored = replacement.acquire_from_snapshot(restored_request, snapshot.clone()).await?;
        let check = restored.exec(&run("assert pathlib.Path('egress-retained').read_text() == 'keep this'\nassert get() == (200, 'authenticated-v2')\nprint('PASS suspend/restore retains files and applies changed network permissions')")).await?;
        ensure!(check.ok, "restore with changed policy failed: {}", check.stderr);
        println!("{}", check.stdout);
        replacement.delete_snapshot(snapshot).await?;
        replacement.terminate(request.clone()).await?;
        Ok(())
    }.await;
    let cleanup = backend.terminate(request).await;
    cleanup?;
    drop(backend);
    drop(raw);
    result
}

#[tokio::test]
async fn configured_listener_advertises_a_separate_address_and_binds_source() {
    use super::transport::{EgressTransport, LocalEgressTransport};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let advertised_address = Ipv4Addr::new(192, 0, 2, 2);
    let transport = LocalEgressTransport::with_config(
        crate::EgressListenConfig {
            bind_address: Ipv4Addr::LOCALHOST,
            advertised_address,
            http_port: 0,
            https_port: 0,
            dns_port: 0,
        },
        &["api.example.com".into()],
    )
    .await
    .unwrap();
    let endpoints = transport.endpoints();
    for endpoint in [endpoints.http, endpoints.https, endpoints.dns] {
        assert_eq!(*endpoint.ip(), advertised_address);
        assert_ne!(endpoint.port(), 0);
    }
    transport.bind_source(Ipv4Addr::LOCALHOST).await.unwrap();
    assert!(transport.bind_source(Ipv4Addr::LOCALHOST).await.is_err());
    let mut client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, endpoints.https.port()))
        .await
        .unwrap();
    let mut stream = transport.accept(true).await.unwrap();
    client.write_all(b"request").await.unwrap();
    let mut buffer = [0; 7];
    stream.read_exact(&mut buffer).await.unwrap();
    assert_eq!(&buffer, b"request");
    transport.close();
    assert!(transport.accept(true).await.is_err());
}

#[tokio::test]
async fn closing_transport_releases_fixed_ports_with_retained_handles() -> Result<()> {
    let address = host_ip()?;
    let transport = Arc::new(LocalEgressTransport::bind(address, &HashSet::new()).await?);
    let endpoints = transport.endpoints();
    let accepting_transport = transport.clone();
    let accepting = tokio::spawn(async move { accepting_transport.accept(false).await });
    tokio::task::yield_now().await;
    transport.close();
    let replacement = LocalEgressTransport::with_config(
        crate::EgressListenConfig {
            bind_address: address,
            advertised_address: address,
            http_port: endpoints.http.port(),
            https_port: endpoints.https.port(),
            dns_port: endpoints.dns.port(),
        },
        &[],
    )
    .await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(1), accepting)
            .await??
            .is_err()
    );
    assert!(transport.is_closed());
    assert_eq!(replacement.endpoints(), endpoints);
    replacement.close();
    Ok(())
}

#[tokio::test]
async fn wildcard_listener_dns_replies_from_the_advertised_address_on_both_protocols() -> Result<()>
{
    use hickory_proto::{op::Query, rr::Name};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let address = host_ip()?;
    let transport = LocalEgressTransport::with_config(
        crate::EgressListenConfig {
            bind_address: Ipv4Addr::UNSPECIFIED,
            advertised_address: address,
            http_port: 0,
            https_port: 0,
            dns_port: 0,
        },
        &["api.test".into()],
    )
    .await?;
    transport.bind_source(address).await?;
    let mut query = Message::new();
    query.set_id(456).add_query(Query::query(
        Name::from_ascii("blocked.test")?,
        RecordType::A,
    ));
    let bytes = query.to_vec()?;
    let udp = tokio::net::UdpSocket::bind((address, 0)).await?;
    udp.connect(transport.endpoints().dns).await?;
    udp.send(&bytes).await?;
    let mut answer = [0; 4096];
    let size = tokio::time::timeout(Duration::from_secs(1), udp.recv(&mut answer)).await??;
    let response = Message::from_vec(&answer[..size])?;
    assert_eq!(response.id(), 456);
    assert_eq!(response.response_code(), ResponseCode::NXDomain);
    let mut tcp = tokio::net::TcpStream::connect(transport.endpoints().dns).await?;
    tcp.write_u16(bytes.len().try_into()?).await?;
    tcp.write_all(&bytes).await?;
    let size = tcp.read_u16().await?;
    let mut answer = vec![0; usize::from(size)];
    tcp.read_exact(&mut answer).await?;
    assert_eq!(
        Message::from_vec(&answer)?.response_code(),
        ResponseCode::NXDomain
    );
    transport.close();
    Ok(())
}

#[tokio::test]
async fn response_connection_list_does_not_fail_a_completed_write() -> Result<()> {
    let upstream = Upstream::start().await?;
    let (proxy, proxy_client) = bound_proxy(&upstream, "one", TestResolver::new()).await?;
    let response = proxy_client.post("https://api.test/hop").send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("x-hop"));
    assert_eq!(response.text().await?, "anonymous");
    proxy.shutdown().await
}

#[tokio::test]
async fn pooled_clients_reuse_connections_but_follow_changed_dns() -> Result<()> {
    struct ChangingUpstream(RwLock<TestUpstream>);
    #[async_trait]
    impl UpstreamResolver for ChangingUpstream {
        async fn resolve(&self, host: &str, port: u16) -> Result<ResolvedUpstream> {
            self.0.read().await.resolve(host, port).await
        }
    }
    let first = Upstream::start().await?;
    let second = Upstream::start().await?;
    let upstream = Arc::new(ChangingUpstream(RwLock::new(first.config.clone())));
    let state = State::new(
        identity("one"),
        policy(),
        Some(TestResolver::new()),
        upstream.clone(),
    )?;
    for _ in 0..2 {
        assert_eq!(
            state
                .client("api.test", 443)
                .await?
                .get("https://api.test/auth")
                .send()
                .await?
                .text()
                .await?,
            "anonymous"
        );
    }
    assert_eq!(first.connections.load(Ordering::SeqCst), 1);
    *upstream.0.write().await = second.config.clone();
    assert_eq!(
        state
            .client("api.test", 443)
            .await?
            .get("https://api.test/auth")
            .send()
            .await?
            .text()
            .await?,
        "anonymous"
    );
    assert_eq!(first.connections.load(Ordering::SeqCst), 1);
    assert_eq!(second.connections.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn quiet_response_stream_survives_past_the_request_io_timeout() -> Result<()> {
    let upstream = Upstream::start().await?;
    let (proxy, proxy_client) = bound_proxy(&upstream, "one", TestResolver::new()).await?;
    let mut response = proxy_client
        .get("https://api.test/sse")
        .timeout(IO_TIMEOUT * 2)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.chunk().await?.unwrap(), "first\n");
    // Advance only while the established stream is idle; resume real time before
    // waiting for OS socket readiness, which Tokio's clock does not simulate.
    tokio::time::pause();
    tokio::time::advance(IO_TIMEOUT + Duration::from_secs(1)).await;
    tokio::time::resume();
    assert_eq!(response.chunk().await?.unwrap(), "last\n");
    assert!(response.chunk().await?.is_none());
    proxy.shutdown().await
}

struct RefreshResolver {
    value: std::sync::Mutex<String>,
    calls: AtomicUsize,
    error: Mutex<Option<EgressError>>,
}

#[async_trait]
impl EgressCredentialResolver for RefreshResolver {
    async fn resolve(
        &self,
        _: &EgressIdentity,
        _: &str,
        _: &EgressDestination,
    ) -> Result<String, EgressError> {
        Ok(self.value.lock().unwrap().clone())
    }
    async fn refresh(
        &self,
        _: &EgressIdentity,
        _: &str,
        _: &EgressDestination,
        rejected: &str,
    ) -> Result<Option<String>, EgressError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.error.lock().unwrap().take() {
            return Err(error);
        }
        let mut value = self.value.lock().unwrap();
        if *value == rejected {
            *value = "canary-v2".into();
        }
        Ok((value.as_str() != rejected).then(|| value.clone()))
    }
}

#[tokio::test]
async fn oauth_retries_once_with_the_original_mcp_body_and_session() -> Result<()> {
    let upstream = Upstream::start().await?;
    for (path, status, refreshes) in [
        ("refresh", StatusCode::OK, 1),
        ("reject", StatusCode::UNAUTHORIZED, 1),
        ("forbidden", StatusCode::FORBIDDEN, 0),
    ] {
        let resolver = Arc::new(RefreshResolver {
            value: std::sync::Mutex::new("canary-v1".into()),
            calls: AtomicUsize::new(0),
            error: Mutex::new(None),
        });
        let proxy = upstream.proxy(host_ip()?, path, resolver.clone()).await?;
        proxy.bind_source(host_ip()?).await?;
        let body = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"fetch"}}"#;
        let response = client(&proxy)?
            .post(format!("https://api.test/{path}"))
            .header(
                "authorization",
                format!("Bearer {}", proxy.environment()["TEST_API_KEY"]),
            )
            .header("mcp-session-id", "native-session")
            .body(body)
            .send()
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["mcp-session-id"], "native-session");
        assert_eq!(response.text().await?, body);
        assert_eq!(resolver.calls.load(Ordering::SeqCst), refreshes);
        proxy.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn credential_refresh_preserves_rejections_and_hides_internal_errors() -> Result<()> {
    let upstream = Upstream::start().await?;
    for (error, status, message) in [
        (
            EgressError::Rejected("Refresh rejected.".into()),
            StatusCode::FORBIDDEN,
            "Refresh rejected.\n",
        ),
        (
            EgressError::Denied(anyhow!("private policy details")),
            StatusCode::BAD_GATEWAY,
            "egress request denied or upstream unavailable\n",
        ),
        (
            EgressError::Internal(anyhow!("private refresh details")),
            StatusCode::BAD_GATEWAY,
            "egress request denied or upstream unavailable\n",
        ),
    ] {
        let resolver = Arc::new(RefreshResolver {
            value: Mutex::new("canary-v1".into()),
            calls: AtomicUsize::new(0),
            error: Mutex::new(Some(error)),
        });
        let (proxy, proxy_client) =
            bound_proxy(&upstream, "refresh-error", resolver.clone()).await?;
        let response = proxy_client
            .post("https://api.test/refresh")
            .bearer_auth(&proxy.environment()["TEST_API_KEY"])
            .send()
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(response.text().await?, message);
        assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
        assert!(resolver.error.lock().unwrap().is_none());
        proxy.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn proxy_starts_without_a_sandbox_backend() -> Result<()> {
    let transport = Arc::new(
        LocalEgressTransport::bind(host_ip()?, &HashSet::from(["api.test".into()])).await?,
    );
    let proxy = EgressProxy::start(
        identity("hosted"),
        policy(),
        Some(TestResolver::new()),
        transport.clone(),
        CancellationToken::new(),
    )
    .await?;
    proxy.bind_source(host_ip()?).await?;
    assert_eq!(proxy.endpoints(), transport.endpoints());
    assert!(proxy.ca_pem().contains("BEGIN CERTIFICATE"));
    assert!(proxy.environment()["TEST_API_KEY"].starts_with(PLACEHOLDER_PREFIX));
    proxy.shutdown().await?;
    assert!(transport.is_closed());
    Ok(())
}

#[tokio::test]
async fn transparent_unrestricted_egress_intercepts_credentials_and_preserves_public_tls()
-> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let mut config = policy();
    config.networking = SandboxNetworkPolicy::Unrestricted;
    let proxy = upstream
        .proxy_with_policy(host_ip()?, "one", resolver.clone(), config.clone())
        .await?;
    let other = upstream
        .proxy_with_policy(host_ip()?, "two", resolver.clone(), config)
        .await?;
    proxy.bind_source(host_ip()?).await?;
    other.bind_source(host_ip()?).await?;
    let first_client = client(&proxy)?;
    let placeholder = &proxy.environment()["TEST_API_KEY"];
    assert!(
        !proxy
            .environment()
            .keys()
            .any(|key| key.to_ascii_uppercase().ends_with("_PROXY"))
    );
    for (value, expected) in [
        ("canary-v1", "authenticated-v1"),
        ("canary-v2", "authenticated-v2"),
    ] {
        *resolver.value.write().await = Some(value.into());
        assert_eq!(
            first_client
                .get("https://api.test/auth")
                .bearer_auth(placeholder)
                .send()
                .await?
                .text()
                .await?,
            expected
        );
    }
    assert_eq!(
        client(&other)?
            .get("https://api.test/auth")
            .bearer_auth(placeholder)
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );
    *resolver.value.write().await = None;
    assert_eq!(
        first_client
            .get("https://api.test/auth")
            .bearer_auth(placeholder)
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );
    // Only the upstream CA is trusted: a public connection must not be intercepted.
    let public = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_pem(
            upstream.config.ca_pem.as_bytes(),
        )?)
        .resolve("public.test", proxy.endpoints().https.into())
        .timeout(Duration::from_secs(5))
        .build()?;
    assert_eq!(
        public
            .get("https://public.test/auth")
            .send()
            .await?
            .text()
            .await?,
        "anonymous"
    );
    assert!(
        first_client
            .get("https://public.test/auth")
            .send()
            .await
            .is_err()
    );
    proxy.shutdown().await?;
    other.shutdown().await?;
    Ok(())
}

#[test]
fn unrestricted_dns_answers_without_adding_credential_hosts() -> Result<()> {
    use hickory_proto::op::Query;
    use hickory_proto::rr::Name;
    let mut query = Message::new();
    query.add_query(Query::query(
        Name::from_ascii("public.test")?,
        RecordType::A,
    ));
    let unrestricted = Message::from_vec(&dns_response(None, &query.to_vec()?)?)?;
    assert_eq!(unrestricted.answers().len(), 1);
    let empty = HashSet::new();
    let restricted = Message::from_vec(&dns_response(Some(&empty), &query.to_vec()?)?)?;
    assert_eq!(restricted.response_code(), ResponseCode::NXDomain);
    Ok(())
}

#[tokio::test]
async fn explicit_proxy_reuses_credential_substitution_and_isolates_sandboxes() -> Result<()> {
    use super::explicit::ExplicitProxy;
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let mut config = policy();
    config.networking = SandboxNetworkPolicy::Unrestricted;
    let start = |id| {
        State::new(
            identity(id),
            config.clone(),
            Some(resolver.clone()),
            Arc::new(upstream.config.clone()),
        )
    };
    let first = ExplicitProxy::with_listener(
        start("first")?,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?,
        "127.0.0.1",
    )
    .await?;
    let second = ExplicitProxy::with_listener(
        start("second")?,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?,
        "127.0.0.1",
    )
    .await?;
    let port = url::Url::parse(&first.environment["HTTPS_PROXY"])?
        .port()
        .unwrap();
    assert!(
        tokio::net::TcpStream::connect((host_ip()?, port))
            .await
            .is_err()
    );
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&first.environment["HTTPS_PROXY"])?)
        .add_root_certificate(reqwest::Certificate::from_pem(first.ca_pem.as_bytes())?)
        .add_root_certificate(reqwest::Certificate::from_pem(
            upstream.config.ca_pem.as_bytes(),
        )?)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()?;
    let placeholder = &first.environment["TEST_API_KEY"];
    assert!(placeholder.starts_with(PLACEHOLDER_PREFIX));
    for (value, expected) in [
        ("canary-v1", "authenticated-v1"),
        ("canary-v2", "authenticated-v2"),
    ] {
        *resolver.value.write().await = Some(value.into());
        assert_eq!(
            client
                .get("https://api.test/auth")
                .bearer_auth(placeholder)
                .send()
                .await?
                .text()
                .await?,
            expected
        );
    }
    assert_eq!(
        client
            .get("https://api.test/auth")
            .bearer_auth(&second.environment["TEST_API_KEY"])
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(
        client
            .get("https://public.test/auth")
            .send()
            .await?
            .text()
            .await?,
        "anonymous"
    );
    let mut stream = client.get("https://api.test/sse").send().await?;
    assert_eq!(
        stream
            .chunk()
            .await?
            .context("missing first stream event")?
            .as_ref(),
        b"first\n"
    );
    tokio::time::pause();
    tokio::time::advance(IO_TIMEOUT + Duration::from_secs(1)).await;
    tokio::time::resume();
    assert_eq!(
        stream
            .chunk()
            .await?
            .context("missing last stream event")?
            .as_ref(),
        b"last\n"
    );
    *resolver.value.write().await = Some("canary-v1".into());
    assert_eq!(
        client
            .get(format!("https://api.test{GIT_REFS_PATH}"))
            .basic_auth("x-access-token", Some(placeholder))
            .header("git-protocol", "version=2")
            .send()
            .await?
            .text()
            .await?,
        "refs"
    );
    assert_eq!(
        client
            .get("https://api.test/auth")
            .basic_auth("x-access-token", Some(&second.environment["TEST_API_KEY"]))
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(
        client
            .get("http://api.test/auth")
            .basic_auth("x-access-token", Some(placeholder))
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );
    *resolver.value.write().await = None;
    let rejected = client
        .get("https://api.test/auth")
        .bearer_auth(placeholder)
        .send()
        .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_GATEWAY);
    assert!(!rejected.text().await?.contains("canary"));
    assert!(
        resolver
            .uses
            .read()
            .await
            .iter()
            .all(|(sandbox, _, host)| sandbox == "first" && host == "api.test")
    );
    let mut unauthenticated = url::Url::parse(&first.environment["HTTPS_PROXY"])?;
    unauthenticated.set_username("").unwrap();
    unauthenticated.set_password(None).unwrap();
    let denied = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(unauthenticated.as_str())?)
        .build()?;
    assert_eq!(
        denied.get("http://api.test/auth").send().await?.status(),
        StatusCode::PROXY_AUTHENTICATION_REQUIRED
    );
    assert!(denied.get("https://api.test/auth").send().await.is_err());
    first.close();
    assert!(client.get("https://api.test/auth").send().await.is_err());
    second.close();
    Ok(())
}

#[tokio::test]
async fn explicit_proxy_enforces_host_policy_without_credentials() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let state = State::new(
        identity("limited"),
        policy(),
        Some(resolver.clone()),
        Arc::new(upstream.config.clone()),
    )?;
    let proxy = ExplicitProxy::with_listener(
        state,
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?,
        "127.0.0.1",
    )
    .await?;
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(&proxy.environment["HTTPS_PROXY"])?)
        .add_root_certificate(reqwest::Certificate::from_pem(proxy.ca_pem.as_bytes())?)
        .timeout(Duration::from_secs(5))
        .build()?;
    for url in ["https://blocked.test/auth", "https://api.test:8443/auth"] {
        assert!(client.get(url).send().await.is_err(), "{url}");
    }
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    assert_eq!(
        client
            .get("https://api.test/auth")
            .header(HOST, "public.test")
            .send()
            .await?
            .status(),
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    assert_eq!(
        client
            .get("https://public.test/auth")
            .send()
            .await?
            .text()
            .await?,
        "anonymous"
    );
    assert!(resolver.uses.read().await.is_empty());
    proxy.close();
    Ok(())
}

struct TestProxyAuthorizer {
    sessions: HashMap<String, ProxySession>,
    ca_pem: String,
    calls: AtomicUsize,
}

impl TestProxyAuthorizer {
    fn client(&self, address: SocketAddr, password: &str) -> Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .proxy(
                reqwest::Proxy::https(format!("http://{address}"))?.basic_auth("sandbox", password),
            )
            .add_root_certificate(reqwest::Certificate::from_pem(self.ca_pem.as_bytes())?)
            .timeout(Duration::from_secs(5))
            .build()?)
    }

    fn new(upstream: &Upstream) -> Result<Arc<Self>> {
        let (ca_pem, tls) = tls_configuration(vec!["api.test".into(), "public.test".into()])?;
        let mut sessions = HashMap::new();
        for (name, value) in [("first", "canary-v1"), ("second", "canary-v2")] {
            let resolver = Arc::new(TestResolver {
                value: RwLock::new(Some(value.into())),
                uses: RwLock::new(Vec::new()),
                rejection: Mutex::new(None),
            });
            let state = State::new(
                identity(name),
                policy(),
                Some(resolver),
                Arc::new(upstream.config.clone()),
            )?;
            sessions.insert(
                name.into(),
                ProxySession {
                    state: Arc::new(state),
                    tls: tls.clone(),
                },
            );
        }
        Ok(Arc::new(Self {
            sessions,
            ca_pem,
            calls: AtomicUsize::new(0),
        }))
    }
}

#[async_trait]
impl ProxyAuthorizer for TestProxyAuthorizer {
    async fn authorize(
        &self,
        username: &str,
        password: &str,
        _host: &str,
    ) -> Result<Option<ProxySession>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if password == "unavailable" {
            bail!("authorization service unavailable");
        }
        if password == "slow" {
            return std::future::pending().await;
        }
        Ok((username == "sandbox")
            .then(|| self.sessions.get(password).cloned())
            .flatten())
    }
}

async fn send_proxy_request(
    address: SocketAddr,
    request: &str,
) -> Result<(tokio::net::TcpStream, String)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream.write_all(request.as_bytes()).await?;
    let response = tokio::time::timeout(IO_TIMEOUT, async {
        let mut response = Vec::new();
        loop {
            response.push(stream.read_u8().await?);
            if response.ends_with(b"\r\n\r\n") {
                return Ok::<_, anyhow::Error>(String::from_utf8(response)?);
            }
        }
    })
    .await??;
    Ok((stream, response))
}

fn proxy_connect_request(password: &str) -> String {
    format!(
        "CONNECT api.test:443 HTTP/1.1\r\nHost: api.test:443\r\nProxy-Authorization: Basic {}\r\n\r\n",
        base64::engine::general_purpose::STANDARD.encode(format!("sandbox:{password}")),
    )
}

#[tokio::test]
async fn hosted_proxy_selects_and_isolates_sessions_on_one_listener() -> Result<()> {
    let upstream = Upstream::start().await?;
    let authorizer = TestProxyAuthorizer::new(&upstream)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let cancel = CancellationToken::new();
    let server = tokio::spawn(serve_connect_proxy(
        listener,
        authorizer.clone(),
        cancel.clone(),
    ));
    let valid = proxy_connect_request("first");
    for request in [
        valid.replacen("CONNECT api.test:443", "CONNECT api.test:8443", 1),
        valid.replace("Host: api.test:443", "Host: public.test:443"),
        valid.replace(
            "Host: api.test:443",
            "Host: api.test:443\r\nHost: api.test:443",
        ),
        valid.replacen("CONNECT api.test:443", "CONNECT user@api.test:443", 1),
        valid.replacen("CONNECT api.test:443", "CONNECT https://api.test:443/", 1),
        valid.replace(
            "Host: api.test:443",
            "Host: api.test:443\r\nContent-Length: 1",
        ),
        valid.replace(
            "Host: api.test:443",
            "Host: api.test:443\r\nTransfer-Encoding: chunked",
        ),
    ] {
        let (_, response) = send_proxy_request(address, &request).await?;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    }
    for request in [
        "CONNECT api.test:443 HTTP/1.1\r\nHost: api.test:443\r\n\r\n",
        "CONNECT api.test:443 HTTP/1.1\r\nHost: api.test:443\r\nProxy-Authorization: Basic bad\r\n\r\n",
    ] {
        let (_, response) = send_proxy_request(address, request).await?;
        assert!(response.starts_with("HTTP/1.1 407"), "{response}");
    }
    let (_, response) = send_proxy_request(
        address,
        "GET http://api.test/ HTTP/1.1\r\nHost: api.test\r\n\r\n",
    )
    .await?;
    assert!(response.starts_with("HTTP/1.1 405"));
    assert_eq!(authorizer.calls.load(Ordering::SeqCst), 0);
    for (password, status) in [("unknown", "407"), ("unavailable", "503")] {
        let (_, response) = send_proxy_request(address, &proxy_connect_request(password)).await?;
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{response}"
        );
    }
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    for (password, expected) in [
        ("first", "authenticated-v1"),
        ("second", "authenticated-v2"),
    ] {
        let client = authorizer.client(address, password)?;
        let session = &authorizer.sessions[password];
        assert_eq!(
            client
                .get("https://api.test/auth")
                .bearer_auth(&session.state.bindings[0].placeholder)
                .send()
                .await?
                .text()
                .await?,
            expected,
        );
        let other = &authorizer.sessions[if password == "first" {
            "second"
        } else {
            "first"
        }];
        assert_eq!(
            client
                .get("https://api.test/auth")
                .bearer_auth(&other.state.bindings[0].placeholder)
                .send()
                .await?
                .status(),
            StatusCode::BAD_GATEWAY,
        );
        assert!(
            client
                .get("https://blocked.test/auth")
                .send()
                .await
                .is_err()
        );
    }
    cancel.cancel();
    server.await??;
    Ok(())
}

async fn worker_proxy(config: ExternalProxyConfig, policy: &EgressPolicy) -> Result<EgressProxy> {
    let state = State::with_external_proxy(identity("worker"), policy.clone(), config)?;
    assert!(state.resolver.is_none());
    let transport = Arc::new(
        LocalEgressTransport::with_config(
            crate::EgressListenConfig {
                bind_address: host_ip()?,
                advertised_address: host_ip()?,
                http_port: 0,
                https_port: 0,
                dns_port: 0,
            },
            &["api.test".into()],
        )
        .await?,
    );
    let proxy =
        EgressProxy::start_with_transport(transport, state, CancellationToken::new()).await?;
    proxy.bind_source(host_ip()?).await?;
    Ok(proxy)
}

#[tokio::test]
async fn hosted_proxy_routes_private_streams_by_session_without_dns_fallback() -> Result<()> {
    let upstream = Upstream::start().await?;
    let mut authorizer = TestProxyAuthorizer::new(&upstream)?;
    let sessions = &mut Arc::get_mut(&mut authorizer).unwrap().sessions;
    let (accept, mut incoming) = mpsc::unbounded_channel();
    let first = sessions
        .remove("first")
        .unwrap()
        .with_http_stream("API.test", move || {
            let (client, server) = tokio::io::duplex(4096);
            accept.send(server).unwrap();
            async move { Ok(Box::pin(client) as crate::BoxSandboxTcpStream) }
        })?
        .with_http_stream("public.test", || async { bail!("service stopped") })?
        .with_upstream("API.test", |destination| {
            Ok(format!("http://api.test/v1{}", destination.path).parse()?)
        })?;
    sessions.insert("first".into(), first);

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let cancel = CancellationToken::new();
    let server = tokio::spawn(serve_connect_proxy(
        listener,
        authorizer.clone(),
        cancel.clone(),
    ));
    let placeholder = &authorizer.sessions["first"].state.bindings[0].placeholder;
    let worker = worker_proxy(
        ExternalProxyConfig {
            url: format!("http://{address}").parse()?,
            username: "sandbox".into(),
            password: "first".into(),
            ca_pem: authorizer.ca_pem.clone(),
            environment: HashMap::from([("TEST_API_KEY".into(), placeholder.clone())]),
            credential_authorizations: HashMap::new(),
        },
        &policy(),
    )
    .await?;
    let first = authorizer.client(address, "first")?;
    for caller in [first.clone(), client(&worker)?] {
        let request = async {
            let mut response = caller
                .post("https://api.test/messages?cursor=1")
                .bearer_auth(placeholder)
                .body("hello")
                .send()
                .await?;
            assert_eq!(response.chunk().await?.unwrap(), "hello");
            Ok::<_, anyhow::Error>(())
        };
        let service = async {
            let stream = incoming.recv().await.unwrap();
            let echo = service_fn(|request: Request<Incoming>| async move {
                use futures::StreamExt;
                assert_eq!(request.method(), Method::POST);
                assert_eq!(request.uri(), "/v1/messages?cursor=1");
                assert_eq!(request.headers()[HOST], "api.test");
                assert_eq!(request.headers()["authorization"], "Bearer canary-v1");
                assert!(!request.headers().contains_key("proxy-authorization"));
                let body = request.into_body().collect().await.unwrap().to_bytes();
                let stream = futures::stream::iter([Ok::<_, Infallible>(Frame::data(body))])
                    .chain(futures::stream::pending());
                Ok::<_, Infallible>(Response::new(StreamBody::new(stream)))
            });
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), echo)
                .await
        };
        tokio::select! {
            result = request => result?,
            result = service => panic!("stream ended before the first chunk arrived: {result:?}"),
        }
    }
    worker.shutdown().await?;
    let failed = first.get("https://public.test/auth").send().await?;
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);

    let other = authorizer
        .client(address, "second")?
        .get("https://api.test/auth")
        .send()
        .await?;
    assert_eq!(other.text().await?, "anonymous");
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 1);
    cancel.cancel();
    server.await??;
    Ok(())
}

// With `proxy_authorizes_https`, a worker sends HTTPS for a host outside its own policy to the
// external proxy, which decides. Without it, the worker rejects the host itself.
#[tokio::test]
async fn worker_lets_the_external_proxy_authorize_https_hosts() -> Result<()> {
    let upstream = Upstream::start().await?;
    let authorizer = TestProxyAuthorizer::new(&upstream)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let cancel = CancellationToken::new();
    let server = tokio::spawn(serve_connect_proxy(
        listener,
        authorizer.clone(),
        cancel.clone(),
    ));
    for delegated in [false, true] {
        let policy = EgressPolicy {
            networking: SandboxNetworkPolicy::Limited {
                allowed_hosts: vec!["api.test".into()],
            },
            credentials: Vec::new(),
            proxy_authorizes_https: delegated,
            ..policy()
        };
        let worker = worker_proxy(
            ExternalProxyConfig {
                url: format!("http://{address}").parse()?,
                username: "sandbox".into(),
                password: "second".into(),
                ca_pem: authorizer.ca_pem.clone(),
                environment: HashMap::new(),
                credential_authorizations: HashMap::new(),
            },
            &policy,
        )
        .await?;
        let response = client(&worker)?
            .get("https://public.test/auth")
            .send()
            .await;
        if delegated {
            assert_eq!(response?.text().await?, "anonymous");
        } else {
            assert!(response.is_err());
        }
        worker.shutdown().await?;
    }
    cancel.cancel();
    server.await??;
    Ok(())
}

#[tokio::test]
async fn hosted_proxy_sends_a_host_to_another_url_with_the_credentials_headers() -> Result<()> {
    let upstream = Upstream::start().await?;
    let service = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let service_url = format!("http://{}/base", service.local_addr()?);
    let service = tokio::spawn(async move {
        loop {
            let (stream, _) = service.accept().await.unwrap();
            tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(
                TokioIo::new(stream),
                service_fn(|request: Request<Incoming>| async move {
                    let header = |name| {
                        request
                            .headers()
                            .get(name)
                            .and_then(|value: &HeaderValue| value.to_str().ok())
                            .unwrap_or("none")
                    };
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(format!(
                        "{} {} {}",
                        request.uri(),
                        header("authorization"),
                        header("x-account"),
                    )))))
                }),
            ));
        }
    });
    let mut authorizer = TestProxyAuthorizer::new(&upstream)?;
    let sessions = &mut Arc::get_mut(&mut authorizer).unwrap().sessions;
    let session = sessions
        .remove("first")
        .unwrap()
        .with_upstream("API.test", move |destination| {
            Ok(format!("{service_url}{}", destination.path).parse()?)
        })?;
    let placeholder = session.state.bindings[0].placeholder.clone();
    sessions.insert("first".into(), session);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let cancel = CancellationToken::new();
    let server = tokio::spawn(serve_connect_proxy(
        listener,
        authorizer.clone(),
        cancel.clone(),
    ));
    let client = authorizer.client(address, "first")?;
    for (key, expected) in [
        (placeholder.as_str(), "Bearer canary-v1 trusted"),
        ("own-key", "Bearer own-key forged"),
    ] {
        let response = client
            .get("https://api.test/logs?page=1")
            .bearer_auth(key)
            .header("x-account", "forged")
            .send()
            .await?;
        assert_eq!(
            response.text().await?,
            format!("/base/logs?page=1 {expected}")
        );
    }
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    service.abort();
    cancel.cancel();
    server.await??;
    Ok(())
}

#[tokio::test]
async fn hosted_proxy_bounds_connections_and_cancels_pending_tls() -> Result<()> {
    use tokio::io::AsyncReadExt;
    let upstream = Upstream::start().await?;
    let authorizer = TestProxyAuthorizer::new(&upstream)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let cancel = CancellationToken::new();
    let server = tokio::spawn(explicit::serve_explicit(
        listener,
        authorizer,
        cancel.clone(),
        false,
        1,
    ));
    let (mut active, response) =
        send_proxy_request(address, &proxy_connect_request("first")).await?;
    assert!(response.starts_with("HTTP/1.1 200"));
    let (_, overloaded) = send_proxy_request(address, &proxy_connect_request("first"))
        .await
        .context("reading overload response")?;
    assert!(overloaded.starts_with("HTTP/1.1 503"));
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(1), server).await???;
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), active.read(&mut byte))
            .await?
            .context("checking tunnel closed")?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn hosted_proxy_times_out_authorization_before_accepting_a_tunnel() -> Result<()> {
    let upstream = Upstream::start().await?;
    let authorizer = TestProxyAuthorizer::new(&upstream)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let cancel = CancellationToken::new();
    let server = tokio::spawn(serve_connect_proxy(
        listener,
        authorizer.clone(),
        cancel.clone(),
    ));
    let client =
        tokio::spawn(
            async move { send_proxy_request(address, &proxy_connect_request("slow")).await },
        );
    tokio::time::timeout(Duration::from_secs(2), async {
        while authorizer.calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    tokio::time::pause();
    tokio::time::advance(CONNECT_TIMEOUT + Duration::from_secs(1)).await;
    tokio::time::resume();
    let (_, response) = client.await??;
    assert!(response.starts_with("HTTP/1.1 503"));
    assert_eq!(upstream.connections.load(Ordering::SeqCst), 0);
    cancel.cancel();
    server.await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires SmolVM and EXO_SMOLVM_TEST_IMAGE with curl and CA certificates"]
async fn smolvm_native_proxy_live() -> Result<()> {
    smolvm_proxy_live(false).await
}

#[tokio::test]
#[ignore = "requires SmolVM and EXO_SMOLVM_TEST_IMAGE with gh"]
async fn smolvm_github_cli_live() -> Result<()> {
    smolvm_proxy_live(true).await
}

async fn smolvm_proxy_live(with_gh: bool) -> Result<()> {
    use crate::{
        ManagedSandboxBackend, SandboxCommand, SandboxLifecycleConfig, SandboxRequest,
        SandboxResourceShape, SandboxSpec, SmolvmExecutionMode, SmolvmSandboxBackend,
    };
    let image = std::env::var("EXO_SMOLVM_TEST_IMAGE")?;
    let directory = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let upstream = Upstream::start_with_git(with_gh.then(|| directory.path().to_owned())).await?;
    let resolver = TestResolver::new();
    let mut config = policy();
    config.networking = SandboxNetworkPolicy::Unrestricted;
    config.allowed_tcp_ports = Some(vec![443, 8443]);
    if with_gh {
        config.credentials[0].environment_variable = "GH_TOKEN".into();
        config.credentials[0].networking = CredentialNetworkPolicy::Limited {
            allowed_hosts: vec!["api.github.com".into()],
        };
    }
    let make_backend = || {
        SmolvmSandboxBackend::from_config(crate::SmolvmBackendConfig {
            mode: SmolvmExecutionMode::Warm,
            image_cache: Some(cache.path().to_path_buf()),
            ..Default::default()
        })
        .with_egress(resolver.clone(), Arc::new(upstream.config.clone()))
    };
    let backend = make_backend();
    let image = backend.resolve_image(&image).await?.image;
    let request = SandboxRequest {
        policy: config,
        sandbox_id: format!("smolvm-proxy-{}", uuid::Uuid::new_v4()),
        scope: identity("smolvm-proxy").scope,
        provider_state: None,
        spec: SandboxSpec {
            tcp_ports: vec![],
            image,
            resources: SandboxResourceShape::new(2, 1024),
            mounts: Vec::new(),
            durable_file_systems: Vec::new(),
            default_workdir: "/".into(),
        },
        lifecycle: SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(120)),
        },
    };
    let result = async {
        let handle = backend.acquire(request.clone()).await?;
        let reused = backend.acquire(request.clone()).await?;
        ensure!(handle.id() == reused.id(), "warm sandbox was not reused");
        let mut command = SandboxCommand {
            argv: vec!["sh".into(), "-ec".into(), String::new()],
            env: HashMap::new(),
            display_argv: None,
            cwd: None,
            timeout: Some(Duration::from_secs(20)),
        };
        command.env = HashMap::from([(
            if with_gh { "GH_TOKEN" } else { "TEST_API_KEY" }.into(),
            "caller-supplied-secret".into(),
        )]);
        command.argv[2] = r#"
case "$TEST_API_KEY" in exo_egress_*) ;; *) exit 1;; esac
case "$(env)" in *canary-v1*|*canary-v2*|*caller-supplied-secret*|*HTTPS_PROXY=*|*https_proxy=*|*SMOLVM_INTERCEPTOR_TOKEN=*) exit 1;; esac
curl --noproxy '*' --resolve api.test:443:93.184.216.34 -fsS --max-time 10 https://api.test/auth -H "Authorization: Bearer $TEST_API_KEY"
"#
        .into();
        if with_gh {
            command.argv[2] = r#"
case "$GH_TOKEN" in exo_egress_*) ;; *) exit 1;; esac
case "$(env)" in *canary-v1*|*canary-v2*|*caller-supplied-secret*|*HTTPS_PROXY=*|*https_proxy=*|*SMOLVM_INTERCEPTOR_TOKEN=*) exit 1;; esac
gh api repos/org/repo/pulls/10/reviews --jq '.[0].body'
"#
            .into();
        }
        for (secret, expected) in [
            ("canary-v1", "authenticated-v1"),
            ("canary-v2", "authenticated-v2"),
        ] {
            *resolver.value.write().await = Some(secret.into());
            std::fs::write(directory.path().join("expected-token"), secret)?;
            let expected = if with_gh { "private review" } else { expected };
            let output = handle.exec(&command).await?;
            ensure!(
                output.ok && output.stdout.trim() == expected,
                "proxy request: {} {}",
                output.stdout,
                output.stderr
            );
        }
        if !with_gh {
            use futures::io::{AsyncBufReadExt, BufReader};
            let mut streaming = command.clone();
            streaming.argv[2] = "curl --noproxy '*' --resolve api.test:443:93.184.216.34 -NfsS --max-time 20 https://api.test/sse".into();
            let process = handle.start_process(&streaming).await?;
            let mut stdout = BufReader::new(process.stdout);
            let mut line = String::new();
            stdout.read_line(&mut line).await?;
            ensure!(line == "first\n", "stream did not start: {line:?}");
            let mut changed = request.clone();
            changed.policy.networking = SandboxNetworkPolicy::Limited { allowed_hosts: vec!["api.test".into()] };
            let retained = backend.acquire(changed.clone()).await?;
            ensure!(retained.id() == handle.id(), "policy update replaced the VM");
            line.clear();
            ensure!(tokio::time::timeout(Duration::from_millis(50), stdout.read_line(&mut line)).await.is_err(), "overlapping download was interrupted");
            changed.policy.networking = SandboxNetworkPolicy::Limited { allowed_hosts: vec!["public.test".into()] };
            backend.acquire(changed).await?;
            ensure!(tokio::time::timeout(Duration::from_secs(5), process.wait).await?? != 0, "removed host download continued");
            backend.acquire(request.clone()).await?;
            ensure!(handle.exec(&command).await?.ok, "restored permissions did not apply to the same VM");
        }
        #[cfg(unix)]
        {
            use futures::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
            let mut terminal_command = command.clone();
            terminal_command.argv[2] = format!(
                "stty size; read -r input; test \"$input\" = resized; stty size; {}",
                command.argv[2]
            );
            let mut terminal = handle.start_terminal(
                &terminal_command, crate::SandboxTerminalSize { rows: 24, cols: 80 },
            ).await?;
            let mut output = BufReader::new(terminal.output);
            let mut line = String::new();
            output.read_line(&mut line).await?;
            ensure!(line.trim() == "24 80", "initial terminal size: {line:?}");
            terminal.control.resize(crate::SandboxTerminalSize { rows: 40, cols: 120 }).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            terminal.input.write_all(b"resized\n").await?;
            terminal.input.flush().await?;
            let mut remainder = String::new();
            output.read_to_string(&mut remainder).await?;
            ensure!(terminal.wait.await? == 0, "terminal failed: {remainder}");
            ensure!(remainder.contains("40 120"), "terminal resize failed: {remainder}");
            let expected = if with_gh { "private review" } else { "authenticated-v2" };
            ensure!(remainder.contains(expected), "terminal egress failed: {remainder}");
        }
        let mut save = command.clone();
        save.argv[2] = "printf '%s' retained > /egress-retained".into();
        ensure!(handle.exec(&save).await?.ok, "saving reconnect marker");
        backend.shutdown_egress();
        let replacement = make_backend();
        let handle = replacement.acquire(request.clone()).await?;
        let mut check = command.clone();
        check.argv[2] = format!("test \"$(cat /egress-retained)\" = retained; {}", command.argv[2]);
        let output = handle.exec(&check).await?;
        ensure!(output.ok, "reconnecting sandbox: {}", output.stderr);
        *resolver.value.write().await = None;
        let output = handle.exec(&command).await?;
        ensure!(!output.ok, "revoked credential was still accepted");
        if !with_gh {
            command.env.insert("PUBLIC_CA".into(), upstream.config.ca_pem.clone());
            command.argv[2] = "printf '%s' \"$PUBLIC_CA\" > /tmp/public-ca.pem; curl --noproxy '*' --resolve public.test:443:93.184.216.34 --cacert /tmp/public-ca.pem -fsS --max-time 10 https://public.test/auth".into();
            let output = handle.exec(&command).await?;
            ensure!(
                output.ok && output.stdout == "anonymous",
                "anonymous HTTPS failed: {}",
                output.stderr
            );
            command.argv[2] = "curl --noproxy '*' --resolve public.test:8443:93.184.216.34 --cacert /tmp/public-ca.pem -fsS --max-time 10 https://public.test:8443/auth".into();
            let output = handle.exec(&command).await?;
            ensure!(
                output.ok && output.stdout == "anonymous",
                "opaque TCP relay failed: {}",
                output.stderr
            );
            command.argv[2] = "curl --noproxy '*' --resolve public.test:8444:93.184.216.34 --cacert /tmp/public-ca.pem -fsS --max-time 10 https://public.test:8444/auth".into();
            ensure!(!handle.exec(&command).await?.ok, "blocked TCP port was accepted");
        }
        replacement.shutdown_egress();
        ensure!(handle.exec(&command).await.is_err(), "closed proxy still supplies commands");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    backend.shutdown_egress();
    let cleanup = backend.terminate(request).await;
    cleanup?;
    #[cfg(target_os = "macos")]
    for entry in std::fs::read_dir(cache.path())? {
        let path = entry?.path();
        if path.join("volume.sparseimage").exists() {
            crate::local_volume::unmount_volume(&path)?;
        }
    }
    result
}

#[tokio::test]
async fn proxy_enforces_resource_urls_before_resolving_credentials() -> Result<()> {
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let mut policy = policy();
    policy.credentials[0].networking = CredentialNetworkPolicy::Destinations {
        allowed_destinations: vec![crate::CredentialDestination::Url {
            url: "HTTPS://API.TEST:443/auth?tenant=one".into(),
        }],
    };
    let proxy = upstream
        .proxy_with_policy(host_ip()?, "one", resolver.clone(), policy)
        .await?;
    proxy.bind_source(host_ip()?).await?;
    let client = client(&proxy)?;
    let placeholder = &proxy.environment()["TEST_API_KEY"];
    for (url, allowed) in [
        ("https://api.test/auth?tenant=one", true),
        ("https://api.test/auth?tenant=two", false),
        ("https://api.test/auth", false),
        ("https://api.test/auth/?tenant=one", false),
        ("https://public.test/auth?tenant=one", false),
    ] {
        let response = client
            .get(url)
            .header("authorization", format!("Bearer {placeholder}"))
            .send()
            .await?;
        assert_eq!(response.status().is_success(), allowed, "{url}");
    }
    assert_eq!(resolver.uses.read().await.len(), 1);
    proxy.shutdown().await?;
    Ok(())
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "firecracker"))]
#[tokio::test]
#[ignore = "requires root, Linux/KVM, XFS and the Exo Firecracker artifact bundle"]
async fn firecracker_template_egress_resources_live() -> Result<()> {
    firecracker_template_egress_resources(None).await
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "firecracker"))]
#[tokio::test]
#[ignore = "requires Linux/KVM and EXO_FIRECRACKER_TEST_IMAGE pointing to a Codex ext4 image"]
async fn firecracker_codex_template_egress_resources_live() -> Result<()> {
    firecracker_template_egress_resources(Some(std::env::var("EXO_FIRECRACKER_TEST_IMAGE")?)).await
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), feature = "firecracker"))]
async fn firecracker_template_egress_resources(codex_image: Option<String>) -> Result<()> {
    use crate::resources::{
        MaterializeResourcesRequest, ResourceDefinition, ResourceSource, ResourceStore,
    };
    use crate::{
        ManagedSandboxBackend, ResourceScope, SandboxCommand, SandboxLifecycleConfig, SandboxMount,
        SandboxMountAccess, SandboxRequest, SandboxResourceShape, SandboxSpec,
    };
    let codex = codex_image.is_some();
    let root = crate::live_test_directory("tpl-")?;
    let config = crate::FirecrackerConfig {
        state_root: root.path().join("state"),
        image_size_gib: if codex { 4 } else { 2 },
        allowed_local_images: codex_image.iter().map(std::path::PathBuf::from).collect(),
        workspace_size_gib: 1,
        template_resource_slots: 2,
        network_device_policy: crate::FirecrackerNetworkDevicePolicy::AllSandboxes,
        ..crate::live_test_config()
    };
    let upstream = Upstream::start().await?;
    let resolver = TestResolver::new();
    let backend = crate::FirecrackerSandboxBackend::new(config.clone())
        .await?
        .with_egress(Some(resolver.clone()), Arc::new(upstream.config.clone()));
    let request = SandboxRequest {
        policy: SandboxNetworkPolicy::Disabled.into(),
        sandbox_id: "pristine-template".into(),
        scope: ResourceScope::Global,
        provider_state: None,
        spec: SandboxSpec {
            image: codex_image.unwrap_or_else(|| "docker.io/library/python:3.12-slim".into()),
            resources: SandboxResourceShape::new(1, if codex { 1024 } else { 512 }),
            mounts: vec![],
            durable_file_systems: vec![],
            tcp_ports: vec![8765],
            default_workdir: "/home/exo/workspace".into(),
        },
        lifecycle: SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(300)),
        },
    };
    let command = |script: &str| SandboxCommand {
        argv: vec!["python3".into(), "-c".into(), script.into()],
        env: HashMap::from([("EXO_TEST_CODEX".into(), codex.to_string())]),
        cwd: None,
        display_argv: None,
        timeout: Some(Duration::from_secs(30)),
    };
    let result: Result<()> = async {
        let source = backend.acquire(request.clone()).await?;
        let start = source.exec(&command(r#"
import os, pathlib, subprocess, time, urllib.request
pathlib.Path('prepared').write_text('prepared-server')
with open('/tmp/server.log', 'w') as output:
    subprocess.Popen(['python3', '-m', 'http.server', '8765'], stdout=output, stderr=output, start_new_session=True)
for i in range(100):
    try:
        assert urllib.request.urlopen('http://127.0.0.1:8765/prepared').read() == b'prepared-server'
        break
    except OSError:
        time.sleep(.05)
else:
    raise AssertionError('prepared server never became ready')
if os.environ['EXO_TEST_CODEX'] == 'true':
    with open('/tmp/codex.log', 'w') as output:
        subprocess.Popen(['codex', 'exec-server', '--listen', 'ws://127.0.0.1:41255'], stdout=output, stderr=output, start_new_session=True)
    os.environ['CODEX_EXEC_PORT'] = '41255'
    for i in range(100):
        if subprocess.run(['node', '/usr/local/bin/check-exec-server.mjs'], capture_output=True).returncode == 0:
            break
        time.sleep(.05)
    else:
        raise AssertionError('prepared Codex exec-server never became ready')
"#)).await?;
        ensure!(start.ok, "preparation failed: {}", start.stderr);
        let snapshot = source.snapshot_template(crate::SnapshotKind::Full).await?;
        backend.terminate(request.clone()).await?;
        let source_dir = root.path().join("repository");
        std::fs::create_dir(&source_dir)?;
        std::fs::write(source_dir.join("source.txt"), "pristine")?;
        let store = ResourceStore::image_store(&config.state_root, 1024 * 1024 * 1024)?;
        let resources = store.prepare(vec![ResourceDefinition {
            name: "repository".into(), mount_path: Some("/home/exo/workspace/repository".into()),
            mode: crate::FileSystemMountMode::ReadWrite,
            source: ResourceSource::Directory { path: source_dir },
        }])?;
        let agent = crate::Uuid7::now();
        let mut handles = Vec::new();
        let mut ca_certificates = Vec::new();
        let mut placeholders = Vec::new();
        for index in 0..2 {
            let thread = crate::Uuid7::now();
            let mounts = backend.materialize_resources(MaterializeResourcesRequest {
                agent, thread, resources: resources.clone(), archives: Default::default(),
                credentials: vec![None], resume: false,
            }).await?;
            let mut allocation = request.clone();
            allocation.sandbox_id = format!("template-clone-{index}");
            allocation.scope = ResourceScope::Thread { agent_id: agent, thread_id: thread };
            allocation.policy = policy();
            allocation.policy.networking = SandboxNetworkPolicy::Limited { allowed_hosts: vec!["api.github.com".into()] };
            allocation.policy.credentials[0].networking = CredentialNetworkPolicy::Limited { allowed_hosts: vec!["api.github.com".into()] };
            allocation.spec.mounts = mounts.into_iter().map(|mount| SandboxMount {
                host_path: mount.host_path.into(), guest_path: mount.mount_path, internal: true,
                access: SandboxMountAccess::ReadWrite,
            }).collect();
            let started = std::time::Instant::now();
            let handle = backend.acquire_from_snapshot(allocation.clone(), snapshot.clone()).await?;
            println!("clone {index} restored in {:?}", started.elapsed());
            let check = handle.exec(&command(r#"
import os, pathlib, urllib.request
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
assert opener.open('http://127.0.0.1:8765/prepared').read() == b'prepared-server'
request = urllib.request.Request('https://api.github.com/auth', headers={'Authorization': 'Bearer ' + os.environ['TEST_API_KEY']})
assert opener.open(request).read() == b'authenticated-v1'
assert pathlib.Path('repository/source.txt').read_text() == 'pristine'
assert not pathlib.Path('repository/edit.txt').exists()
pathlib.Path('repository/edit.txt').write_text('private edit')
assert 'HTTPS_PROXY' not in os.environ
print(__import__('hashlib').sha256(pathlib.Path(os.environ['SSL_CERT_FILE']).read_bytes()).hexdigest())
print(os.environ['TEST_API_KEY'])
"#)).await?;
            ensure!(check.ok, "clone check failed: {} {}", check.stdout, check.stderr);
            let mut lines = check.stdout.lines();
            ca_certificates.push(lines.next().context("missing CA certificate hash")?.to_owned());
            placeholders.push(lines.next().context("missing placeholder")?.to_owned());
            let env = handle.command_environment().await?;
            ensure!(env.get("TEST_API_KEY") == placeholders.last(), "shared command environment has stale credentials");
            ensure!(!env.contains_key("HTTPS_PROXY"), "native command environment contains a routing proxy");
            if codex {
                let check = handle.exec(&SandboxCommand {
                    argv: vec!["node".into(), "-e".into(), r#"
const assert = require('node:assert/strict');
const socket = new WebSocket('ws://127.0.0.1:41255');
const pending = new Map();
let nextId = 0;
const exited = Promise.withResolvers();
const timeout = setTimeout(() => { console.error('Codex process timed out'); process.exit(1); }, 15000);
socket.addEventListener('message', event => {
  const message = JSON.parse(event.data);
  if (message.method === 'process/exited') exited.resolve(message.params);
  const entry = pending.get(message.id);
  if (entry) {
    pending.delete(message.id);
    if (message.error) entry.reject(new Error(message.error.message));
    else entry.resolve(message.result);
  }
});
function request(method, params) {
  return new Promise((resolve, reject) => {
    const id = ++nextId;
    pending.set(id, {resolve, reject});
    socket.send(JSON.stringify({id, method, params}));
  });
}
(async () => {
  await new Promise((resolve, reject) => {
    socket.addEventListener('open', resolve, {once: true});
    socket.addEventListener('error', reject, {once: true});
  });
  await request('initialize', {clientName: 'native-template-test'});
  socket.send(JSON.stringify({method: 'initialized', params: {}}));
  await request('process/start', {
    processId: 'fresh-credentials', cwd: 'file:///home/exo/workspace', tty: false,
    argv: ['python3', '-c', "import os, urllib.request; assert 'HTTPS_PROXY' not in os.environ; request = urllib.request.Request('https://api.github.com/auth', headers={'Authorization': 'Bearer ' + os.environ['TEST_API_KEY']}); assert urllib.request.urlopen(request, timeout=10).read() == b'authenticated-v1'"],
    env: process.env,
  });
  assert.equal((await exited.promise).exitCode, 0);
  clearTimeout(timeout);
  socket.close();
})().catch(error => { console.error(error); process.exit(1); });
"#.into()],
                    env: HashMap::new(), display_argv: None, cwd: None,
                    timeout: Some(Duration::from_secs(30)),
                }).await?;
                ensure!(check.ok, "prepared Codex did not forward with fresh credentials: {} {}", check.stdout, check.stderr);
                println!("clone {index}: prestarted Codex used fresh native credentials");
            }
            handles.push((allocation, handle));
        }
        ensure!(ca_certificates[0] != ca_certificates[1], "clones share a CA certificate");
        ensure!(placeholders[0] != placeholders[1], "clones share credentials");
        *resolver.value.write().await = None;
        for (_, handle) in &handles {
            let check = handle.exec(&command(r#"
import os, pathlib, urllib.request, urllib.error
assert pathlib.Path('repository/edit.txt').read_text() == 'private edit'
try:
    urllib.request.urlopen(urllib.request.Request('https://api.github.com/auth', headers={'Authorization': 'Bearer ' + os.environ['TEST_API_KEY']}))
    raise AssertionError('revoked credential was accepted')
except urllib.error.HTTPError:
    pass
"#)).await?;
            ensure!(check.ok, "revocation check failed: {}", check.stderr);
        }
        backend.delete_snapshot(snapshot).await?;
        println!("PASS prepared process, private disks, fresh CA/placeholder and revocation across two restores");
        Ok(())
    }.await;
    backend.terminate_all().await?;
    result
}

#[tokio::test]
async fn native_tls_uses_the_external_proxys_identity_and_credential_resolver() -> Result<()> {
    let upstream = Upstream::start().await?;
    let authorizer = TestProxyAuthorizer::new(&upstream)?;
    let placeholder = authorizer.sessions["first"].state.bindings[0]
        .placeholder
        .clone();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let cancel = CancellationToken::new();
    let server = tokio::spawn(serve_connect_proxy(
        listener,
        authorizer.clone(),
        cancel.clone(),
    ));
    for (password, credentials, expected) in [
        ("first", true, Some("authenticated-v1")),
        ("wrong", true, None),
        ("first", false, Some("anonymous")),
    ] {
        let config = ExternalProxyConfig {
            url: format!("http://{address}").parse()?,
            username: "sandbox".into(),
            password: password.into(),
            ca_pem: authorizer.ca_pem.clone(),
            environment: HashMap::from([("TEST_API_KEY".into(), placeholder.clone())]),
            credential_authorizations: HashMap::new(),
        };
        let mut policy = policy();
        if !credentials {
            policy.credentials.clear();
        }
        let proxy = worker_proxy(config.clone(), &policy).await?;
        assert_eq!(proxy.ca_pem(), authorizer.ca_pem);
        assert_eq!(proxy.environment().get("TEST_API_KEY"), Some(&placeholder));
        let mut request = client(&proxy)?
            .get("https://api.test/auth")
            .header("connection", "close");
        if credentials {
            request = request.header("authorization", format!("Bearer {placeholder}"));
        }
        let response = request.send().await;
        if let Some(expected) = expected {
            assert_eq!(response?.text().await?, expected);
        } else {
            assert!(response.is_err());
        }
        if password == "first" && credentials {
            assert_eq!(upstream.connections.load(Ordering::SeqCst), 1);
            let client = client(&proxy)?;
            let mut authenticated = client
                .get("https://api.test/sse")
                .bearer_auth(&placeholder)
                .send()
                .await?;
            let mut package = client.get("https://public.test/sse").send().await?;
            assert_eq!(authenticated.chunk().await?.unwrap(), "first\n");
            assert_eq!(package.chunk().await?.unwrap(), "first\n");
            let mut next = config;
            next.credential_authorizations
                .insert("test-credential".into(), "next-user".into());
            let state = State::with_external_proxy(identity("worker"), policy.clone(), next)?;
            proxy.update(state, &policy).await?;
            assert!(
                tokio::time::timeout(Duration::from_secs(1), authenticated.chunk())
                    .await?
                    .is_err()
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(50), package.chunk())
                    .await
                    .is_err()
            );
            assert_eq!(
                client
                    .get("https://api.test/auth")
                    .bearer_auth(&placeholder)
                    .send()
                    .await?
                    .text()
                    .await?,
                "authenticated-v1"
            );
        }
        proxy.shutdown().await?;
    }
    cancel.cancel();
    server.await??;
    Ok(())
}
