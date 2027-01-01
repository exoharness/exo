use std::collections::HashSet;
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{DNSClass, RData, Record, RecordType, rdata::A};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::IO_TIMEOUT;
use crate::types::canonical_egress_hosts;
use crate::{BoxSandboxTcpStream, SandboxEgressProxy};

const MAX_DNS_TASKS: usize = 32;
const DNS_BUFFER_SIZE: usize = 4096;
const DNS_BIND_ATTEMPTS: usize = 16;
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

pub(super) const SYNTHETIC_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// The network side of a proxy: endpoint addresses and incoming byte streams.
/// This layer never receives credentials or the TLS signing key.
#[async_trait]
pub trait EgressTransport: Send + Sync {
    fn endpoints(&self) -> SandboxEgressProxy;
    async fn update_policy(&self, _policy: &crate::EgressPolicy) -> Result<()> {
        anyhow::bail!("egress transport does not support policy updates")
    }
    /// Admit the VM only after acquisition has established its source address.
    async fn bind_source(&self, source_ip: Ipv4Addr) -> Result<()>;
    async fn accept(&self, tls: bool) -> Result<BoxSandboxTcpStream>;
    fn is_closed(&self) -> bool;
    /// Stop admission and initiate cleanup, including when called from Drop.
    fn close(&self);
    /// Wait for remote listeners to be released before reusing their ports.
    async fn shutdown(&self) -> Result<()> {
        self.close();
        Ok(())
    }
}

#[async_trait]
pub(crate) trait NetworkDns: Send + Sync {
    async fn resolve(&self, source: Ipv4Addr, host: &str) -> Result<Vec<Ipv4Addr>>;
    async fn update_policy(
        &self,
        _source: Ipv4Addr,
        _policy: &crate::EgressPolicy,
        _endpoints: SandboxEgressProxy,
    ) -> Result<()> {
        Ok(())
    }
}

pub struct LocalEgressTransport {
    endpoints: SandboxEgressProxy,
    http: Socket<TcpListener>,
    https: Socket<TcpListener>,
    dns: Arc<Socket<UdpSocket>>,
    dns_tcp: Arc<Socket<TcpListener>>,
    // Guest IPv4 admitted by accepts_peer. Zero means unbound; bind_source
    // rejects 0.0.0.0 so the sentinel cannot collide with a real source.
    source: Arc<AtomicU32>,
    hosts: Arc<RwLock<Option<HashSet<String>>>>,
    /// Set by `EgressPolicy::proxy_authorizes_https`: DNS answers names outside `hosts` too.
    pub(crate) proxy_authorizes_https: Arc<AtomicBool>,
    resolver: Option<Arc<dyn NetworkDns>>,
    cancel: CancellationToken,
}

// Poll under a short lock instead of holding an Arc to the OS socket across
// await. close() can then drop the descriptor immediately and free its port.
struct Socket<T>(Mutex<Option<T>>);

impl<T> Socket<T> {
    fn new(socket: T) -> Self {
        Self(Mutex::new(Some(socket)))
    }

    fn poll<R>(&self, f: impl FnOnce(&T) -> Poll<io::Result<R>>) -> Poll<io::Result<R>> {
        match self.0.lock().expect("egress socket poisoned").as_ref() {
            Some(socket) => f(socket),
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "egress listener closed",
            ))),
        }
    }

    fn close(&self) {
        self.0.lock().expect("egress socket poisoned").take();
    }
}

impl Socket<TcpListener> {
    async fn accept(&self) -> io::Result<(tokio::net::TcpStream, SocketAddr)> {
        poll_fn(|cx| self.poll(|socket| socket.poll_accept(cx))).await
    }
}

impl Socket<UdpSocket> {
    async fn recv_from(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let mut buffer = ReadBuf::new(buffer);
        let peer = poll_fn(|cx| self.poll(|socket| socket.poll_recv_from(cx, &mut buffer))).await?;
        Ok((buffer.filled().len(), peer))
    }

    async fn send_to(&self, buffer: &[u8], peer: SocketAddr) -> io::Result<usize> {
        poll_fn(|cx| self.poll(|socket| socket.poll_send_to(cx, buffer, peer))).await
    }
}

async fn bind_dns(config: &crate::EgressListenConfig) -> io::Result<(TcpListener, UdpSocket)> {
    let address = if config.bind_address.is_unspecified() {
        config.advertised_address
    } else {
        config.bind_address
    };
    let mut attempt = 0;
    loop {
        attempt += 1;
        let tcp = TcpListener::bind((address, config.dns_port)).await?;
        match UdpSocket::bind(tcp.local_addr()?).await {
            Ok(udp) => return Ok((tcp, udp)),
            Err(error)
                if error.kind() == io::ErrorKind::AddrInUse
                    && config.dns_port == 0
                    && attempt < DNS_BIND_ATTEMPTS =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

impl LocalEgressTransport {
    pub async fn for_hosts(hosts: &[String]) -> Result<Self> {
        Self::for_policy(
            &crate::SandboxNetworkPolicy::Limited {
                allowed_hosts: hosts.to_vec(),
            },
            None,
        )
        .await
    }

    pub async fn with_config(config: crate::EgressListenConfig, hosts: &[String]) -> Result<Self> {
        Self::for_policy(
            &crate::SandboxNetworkPolicy::Limited {
                allowed_hosts: hosts.to_vec(),
            },
            Some(config),
        )
        .await
    }

    pub(crate) async fn for_policy(
        policy: &crate::SandboxNetworkPolicy,
        config: Option<crate::EgressListenConfig>,
    ) -> Result<Self> {
        Self::for_policy_with_dns(policy, config, None).await
    }

    pub(crate) async fn for_policy_with_dns(
        policy: &crate::SandboxNetworkPolicy,
        config: Option<crate::EgressListenConfig>,
        resolver: Option<Arc<dyn NetworkDns>>,
    ) -> Result<Self> {
        let hosts = match policy {
            crate::SandboxNetworkPolicy::Limited { allowed_hosts } => {
                Some(canonical_egress_hosts(allowed_hosts)?)
            }
            crate::SandboxNetworkPolicy::Unrestricted => None,
            crate::SandboxNetworkPolicy::Disabled => Some(HashSet::new()),
        };
        let config = match config {
            Some(config) => config,
            None => {
                let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
                probe.connect((SYNTHETIC_IP, 9)).await?;
                let IpAddr::V4(host_ip) = probe.local_addr()?.ip() else {
                    return Err(anyhow!("egress requires host IPv4 routing"));
                };
                crate::EgressListenConfig {
                    bind_address: host_ip,
                    advertised_address: host_ip,
                    http_port: 0,
                    https_port: 0,
                    dns_port: 0,
                }
            }
        };
        Self::listen(config, hosts, resolver).await
    }

    #[cfg(test)]
    pub(super) async fn bind(host_ip: Ipv4Addr, hosts: &HashSet<String>) -> Result<Self> {
        Self::listen(
            crate::EgressListenConfig {
                bind_address: host_ip,
                advertised_address: host_ip,
                http_port: 0,
                https_port: 0,
                dns_port: 0,
            },
            Some(hosts.clone()),
            None,
        )
        .await
    }

    async fn listen(
        config: crate::EgressListenConfig,
        hosts: Option<HashSet<String>>,
        resolver: Option<Arc<dyn NetworkDns>>,
    ) -> Result<Self> {
        let host_ip = config.advertised_address;
        let http = TcpListener::bind((config.bind_address, config.http_port)).await?;
        let https = TcpListener::bind((config.bind_address, config.https_port)).await?;
        let (dns_tcp, dns) = bind_dns(&config).await?;
        let endpoints = SandboxEgressProxy {
            http: SocketAddrV4::new(host_ip, http.local_addr()?.port()),
            https: SocketAddrV4::new(host_ip, https.local_addr()?.port()),
            dns: SocketAddrV4::new(host_ip, dns.local_addr()?.port()),
        };
        endpoints.validate()?;
        let source = Arc::new(AtomicU32::new(0));
        let cancel = CancellationToken::new();
        let dns = Arc::new(Socket::new(dns));
        let dns_tcp = Arc::new(Socket::new(dns_tcp));
        let hosts = Arc::new(RwLock::new(hosts));
        let proxy_authorizes_https = Arc::new(AtomicBool::new(false));
        tokio::spawn(serve_dns(
            dns.clone(),
            dns_tcp.clone(),
            hosts.clone(),
            proxy_authorizes_https.clone(),
            resolver.clone(),
            source.clone(),
            cancel.clone(),
        ));
        Ok(Self {
            endpoints,
            http: Socket::new(http),
            https: Socket::new(https),
            dns,
            dns_tcp,
            source,
            hosts,
            proxy_authorizes_https,
            resolver,
            cancel,
        })
    }
}

#[async_trait]
impl EgressTransport for LocalEgressTransport {
    fn endpoints(&self) -> SandboxEgressProxy {
        self.endpoints
    }
    async fn update_policy(&self, policy: &crate::EgressPolicy) -> Result<()> {
        let hosts = match &policy.networking {
            crate::SandboxNetworkPolicy::Limited { allowed_hosts } => {
                Some(canonical_egress_hosts(allowed_hosts)?)
            }
            crate::SandboxNetworkPolicy::Unrestricted => None,
            crate::SandboxNetworkPolicy::Disabled => Some(HashSet::new()),
        };
        let mut current = self.hosts.write().await;
        if let Some(resolver) = &self.resolver {
            resolver
                .update_policy(
                    Ipv4Addr::from(self.source.load(Ordering::SeqCst)),
                    policy,
                    self.endpoints,
                )
                .await?;
        }
        *current = hosts;
        self.proxy_authorizes_https
            .store(policy.proxy_authorizes_https, Ordering::SeqCst);
        Ok(())
    }

    async fn bind_source(&self, source_ip: Ipv4Addr) -> Result<()> {
        ensure!(
            !source_ip.is_unspecified() && !source_ip.is_multicast() && !source_ip.is_broadcast(),
            "invalid proxy source address"
        );
        ensure!(!self.is_closed(), "egress listener closed");
        self.source
            .compare_exchange(0, u32::from(source_ip), Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| anyhow!("proxy source identity is already bound"))?;
        Ok(())
    }

    async fn accept(&self, tls: bool) -> Result<BoxSandboxTcpStream> {
        let listener = if tls { &self.https } else { &self.http };
        loop {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(anyhow!("egress listener closed")),
                incoming = listener.accept() => {
                    match incoming {
                        Ok((stream, peer)) if accepts_peer(&self.source, peer) => return Ok(Box::pin(stream)),
                        Ok(_) => {},
                        Err(error) => {
                            tracing::debug!(%error, "egress accept failed; retrying");
                            if !retry_after_error(&self.cancel).await {
                                return Err(anyhow!("egress listener closed"));
                            }
                        }
                    }
                }
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn close(&self) {
        self.cancel.cancel();
        self.http.close();
        self.https.close();
        self.dns.close();
        self.dns_tcp.close();
    }
}

impl Drop for LocalEgressTransport {
    fn drop(&mut self) {
        self.close();
    }
}

fn accepts_peer(source: &AtomicU32, peer: SocketAddr) -> bool {
    let IpAddr::V4(ip) = peer.ip() else {
        return false;
    };
    let source = source.load(Ordering::SeqCst);
    // On macOS, Firecracker connects for the guest, from the Mac's own address. Only such an
    // address can be bound.
    source != 0
        && (source == u32::from(ip)
            || (cfg!(target_os = "macos") && std::net::UdpSocket::bind((ip, 0)).is_ok()))
}

// Back off briefly after a listener error. Returns false once cancelled.
pub(super) async fn retry_after_error(cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(ACCEPT_RETRY_DELAY) => true,
    }
}

async fn serve_dns(
    dns: Arc<Socket<UdpSocket>>,
    tcp: Arc<Socket<TcpListener>>,
    hosts: Arc<RwLock<Option<HashSet<String>>>>,
    any_name: Arc<AtomicBool>,
    resolver: Option<Arc<dyn NetworkDns>>,
    source: Arc<AtomicU32>,
    cancel: CancellationToken,
) {
    let mut tasks = JoinSet::new();
    let mut buffer = [0u8; DNS_BUFFER_SIZE];
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if !matches!(result, Ok(Ok(()))) { tracing::debug!("egress DNS connection failed"); }
            }
            incoming = dns.recv_from(&mut buffer) => {
                let (size, peer) = match incoming {
                    Ok(incoming) => incoming,
                    Err(error) => {
                        tracing::debug!(%error, "egress DNS receive failed; retrying");
                        if retry_after_error(&cancel).await {
                            continue;
                        }
                        break;
                    }
                };
                if !accepts_peer(&source, peer) || tasks.len() >= MAX_DNS_TASKS { continue; }
                let guest = Ipv4Addr::from(source.load(Ordering::SeqCst)).into();
                let hosts = hosts.clone();
                let any_name = any_name.clone();
                let resolver = resolver.clone();
                let dns = dns.clone();
                let query = buffer[..size].to_vec();
                tasks.spawn(async move {
                    let hosts = hosts.read().await;
                    let answer = network_dns_response(hosts.as_ref(), any_name.load(Ordering::SeqCst), resolver.as_deref(), guest, &query).await?;
                    dns.send_to(&answer, peer).await?;
                    Ok::<_, anyhow::Error>(())
                });
            }
            incoming = tcp.accept() => {
                let (mut stream, peer) = match incoming {
                    Ok(incoming) => incoming,
                    Err(error) => {
                        tracing::debug!(%error, "egress DNS accept failed; retrying");
                        if retry_after_error(&cancel).await {
                            continue;
                        }
                        break;
                    }
                };
                if !accepts_peer(&source, peer) || tasks.len() >= MAX_DNS_TASKS { continue; }
                let guest = Ipv4Addr::from(source.load(Ordering::SeqCst)).into();
                let hosts = hosts.clone();
                let any_name = any_name.clone();
                let resolver = resolver.clone();
                tasks.spawn(async move {
                    tokio::time::timeout(IO_TIMEOUT, async {
                        let size = stream.read_u16().await?;
                        ensure!(usize::from(size) <= DNS_BUFFER_SIZE, "DNS request too large");
                        let mut bytes = vec![0; size as usize];
                        stream.read_exact(&mut bytes).await?;
                        let hosts = hosts.read().await;
                        let answer = network_dns_response(hosts.as_ref(), any_name.load(Ordering::SeqCst), resolver.as_deref(), guest, &bytes).await?;
                        stream.write_u16(answer.len().try_into()?).await?;
                        stream.write_all(&answer).await?;
                        Ok::<_, anyhow::Error>(())
                    }).await?
                });
            }
        }
    }
    tasks.shutdown().await;
}
pub(super) async fn network_dns_response(
    hosts: Option<&HashSet<String>>,
    any_name: bool,
    resolver: Option<&dyn NetworkDns>,
    source: IpAddr,
    query: &[u8],
) -> Result<Vec<u8>> {
    let answer = dns_response(hosts, query)?;
    if any_name && Message::from_vec(&answer)?.response_code() == ResponseCode::NXDomain {
        // The external proxy decides whether the host is allowed. Answer with the proxy's address
        // without looking the name up, so the firewall stays closed to it.
        return dns_response(None, query);
    }
    let Some(resolver) = resolver else {
        return Ok(answer);
    };
    let mut answer = Message::from_vec(&answer)?;
    let Some(record) = answer.answers().first() else {
        return Ok(answer.to_vec()?);
    };
    let name = record.name().clone();
    let host = name.to_ascii().trim_end_matches('.').to_owned();
    let IpAddr::V4(source) = source else {
        anyhow::bail!("DNS requires an IPv4 source");
    };
    // Native forwarding needs real addresses. The backend admits them before
    // the guest sees the answer, so a connection cannot race its firewall rule.
    answer.answers_mut().clear();
    match tokio::time::timeout(IO_TIMEOUT, resolver.resolve(source, &host)).await {
        Ok(Ok(addresses)) if !addresses.is_empty() => {
            for address in addresses {
                answer.add_answer(Record::from_rdata(name.clone(), 60, RData::A(A(address))));
            }
        }
        _ => {
            answer.set_response_code(ResponseCode::ServFail);
        }
    }
    Ok(answer.to_vec()?)
}

pub(super) fn dns_response(hosts: Option<&HashSet<String>>, bytes: &[u8]) -> Result<Vec<u8>> {
    let query = Message::from_vec(bytes)?;
    ensure!(
        query.message_type() == MessageType::Query
            && query.op_code() == OpCode::Query
            && query.queries().len() == 1,
        "unsupported DNS query"
    );
    let question = &query.queries()[0];
    let mut response = Message::new();
    response
        .set_id(query.id())
        .set_message_type(MessageType::Response)
        .set_recursion_desired(query.recursion_desired())
        .set_recursion_available(false)
        .add_query(question.clone());
    let host = question
        .name()
        .to_ascii()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if question.query_class() != DNSClass::IN {
        response.set_response_code(ResponseCode::Refused);
    } else if hosts.is_some_and(|hosts| !hosts.contains(&host)) {
        response.set_response_code(ResponseCode::NXDomain);
    } else if question.query_type() == RecordType::A {
        response.add_answer(Record::from_rdata(
            question.name().clone(),
            0,
            RData::A(A(SYNTHETIC_IP)),
        ));
    }
    Ok(response.to_vec()?)
}
