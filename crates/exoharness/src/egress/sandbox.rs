use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
#[cfg(any(feature = "firecracker", test))]
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use anyhow::{Result, ensure};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

#[cfg(any(feature = "firecracker", test))]
use super::EgressTransport;
use super::{EgressCredentialResolver, EgressIdentity, EgressProxy, State, UpstreamResolver};
use crate::{ManagedSandboxHandle, SandboxCommand, SandboxRequest};

use super::PREPARE_TRUST;

// Proxy and guest-side settings for one VM allocation. The handle uses this to
// add placeholders and the CA path to commands; it never passes real secrets.
pub(crate) struct SandboxEgress<P = EgressProxy> {
    pub(crate) proxy: P,
    ca_path: String,
}

#[async_trait::async_trait]
pub(crate) trait SandboxProxy: Send + Sync {
    fn connection(&self) -> &super::ProxyConnection;
    async fn update(&self, state: State, _policy: &crate::EgressPolicy) -> Result<()> {
        self.connection().update(state).await
    }
    fn close(&self) {
        self.connection().close();
    }
    fn is_open(&self) -> bool {
        !self.connection().cancel.is_cancelled()
    }
    async fn shutdown(&self) -> Result<()> {
        self.close();
        Ok(())
    }
}

#[async_trait::async_trait]
impl SandboxProxy for EgressProxy {
    fn connection(&self) -> &super::ProxyConnection {
        &self.connection
    }
    async fn update(&self, state: State, policy: &crate::EgressPolicy) -> Result<()> {
        self.connection.update(state).await?;
        if let Err(error) = self.transport.update_policy(policy).await {
            self.close();
            return Err(error);
        }
        Ok(())
    }
    fn close(&self) {
        EgressProxy::close(self);
    }
    fn is_open(&self) -> bool {
        !self.connection.cancel.is_cancelled() && !self.transport.is_closed()
    }
    async fn shutdown(&self) -> Result<()> {
        self.transport.shutdown().await
    }
}

#[cfg(feature = "firecracker")]
impl SandboxEgress {
    pub(crate) fn endpoints(&self) -> crate::SandboxEgressProxy {
        self.proxy.endpoints()
    }

    pub(crate) async fn initialize(
        &self,
        handle: &dyn ManagedSandboxHandle,
        source: Ipv4Addr,
    ) -> Result<()> {
        self.proxy.bind_source(source).await?;
        self.initialize_trust(handle).await
    }

    pub(crate) fn transport(&self) -> Arc<dyn EgressTransport> {
        self.proxy.transport.clone()
    }
}

/// Install `ca_pem` alongside the guest's system roots at `ca_path`.
pub(crate) async fn install_trust(
    handle: &dyn ManagedSandboxHandle,
    ca_path: &str,
    ca_pem: &str,
) -> Result<()> {
    let prepared = handle
        .exec(&SandboxCommand {
            argv: vec!["/bin/sh".into(), "-c".into(), PREPARE_TRUST.into()],
            env: HashMap::from([
                ("EXO_EGRESS_CA_PATH".into(), ca_path.to_owned()),
                ("EXO_EGRESS_CA_PEM".into(), ca_pem.to_owned()),
            ]),
            display_argv: None,
            cwd: None,
            timeout: Some(Duration::from_secs(30)),
        })
        .await?;
    ensure!(
        prepared.ok,
        "could not prepare sandbox TLS trust: {}",
        prepared.stderr
    );
    Ok(())
}

impl<P: SandboxProxy> SandboxEgress<P> {
    pub(crate) async fn initialize_trust(&self, handle: &dyn ManagedSandboxHandle) -> Result<()> {
        install_trust(handle, &self.ca_path, &self.proxy.connection().ca_pem).await
    }

    pub(crate) fn prepare_command<'a>(
        egress: Option<&Self>,
        command: &'a SandboxCommand,
    ) -> Result<Cow<'a, SandboxCommand>> {
        match egress {
            Some(egress) => Ok(Cow::Owned(egress.command(command)?)),
            None => Ok(Cow::Borrowed(command)),
        }
    }

    pub(crate) fn command(&self, command: &SandboxCommand) -> Result<SandboxCommand> {
        let mut command = command.clone();
        command.env.extend(self.environment()?);
        Ok(command)
    }

    pub(crate) fn environment(&self) -> Result<HashMap<String, String>> {
        ensure!(
            self.is_open(),
            "sandbox egress proxy is closed; acquire the sandbox again"
        );
        let mut env = self
            .proxy
            .connection()
            .environment
            .lock()
            .expect("egress environment poisoned")
            .clone();
        for key in super::TRUST_VARIABLES {
            env.insert(key.into(), self.ca_path.clone());
        }
        Ok(env)
    }

    pub(crate) fn close(&self) {
        self.proxy.close();
    }

    fn is_open(&self) -> bool {
        self.proxy.is_open()
    }
}

struct CachedSandbox<H, P> {
    external_proxy: Option<super::ExternalProxyConfig>,
    request: SandboxRequest,
    handle: Option<Arc<H>>,
    egress: Arc<SandboxEgress<P>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcquisitionMode {
    Acquire,
    Restore,
}

// Shared acquisition logic for native sandbox egress.
// This owns cached handles/proxies, not VM execution or the secret store.
// A hosted backend can own its own allocation lifecycle instead of using this.
pub(crate) struct EgressRuntime<H, P = EgressProxy> {
    resolver: Option<Arc<dyn EgressCredentialResolver>>,
    upstream: Arc<dyn UpstreamResolver>,
    locks: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    sandboxes: Mutex<HashMap<String, CachedSandbox<H, P>>>,
    closed: CancellationToken,
}

impl<H: ManagedSandboxHandle + 'static, P: SandboxProxy> EgressRuntime<H, P> {
    pub(crate) fn new(
        resolver: Option<Arc<dyn EgressCredentialResolver>>,
        upstream: Arc<dyn UpstreamResolver>,
    ) -> Self {
        Self {
            resolver,
            upstream,
            locks: Mutex::new(HashMap::new()),
            sandboxes: Mutex::new(HashMap::new()),
            closed: CancellationToken::new(),
        }
    }

    fn sandboxes(&self) -> MutexGuard<'_, HashMap<String, CachedSandbox<H, P>>> {
        self.sandboxes.lock().expect("egress sandbox map poisoned")
    }

    fn state(
        &self,
        request: &SandboxRequest,
        external_proxy: Option<&super::ExternalProxyConfig>,
    ) -> Result<State> {
        let identity = EgressIdentity {
            sandbox_id: request.sandbox_id.clone(),
            scope: request.scope,
        };
        match external_proxy {
            Some(proxy) => {
                State::with_external_proxy(identity, request.policy.clone(), proxy.clone())
            }
            None => State::new(
                identity,
                request.policy.clone(),
                self.resolver.clone(),
                self.upstream.clone(),
            ),
        }
    }

    fn ensure_open(&self) -> Result<()> {
        ensure!(
            !self.closed.is_cancelled(),
            "sandbox egress runtime is shut down"
        );
        Ok(())
    }

    async fn lock(&self, id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().expect("egress lock map poisoned");
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(id).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(AsyncMutex::new(()));
                    locks.insert(id.to_owned(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }

    // Called by each backend's ManagedSandboxBackend::acquire implementation.
    // `transport` opens listeners locally or in the macOS VM; `build` acquires the
    // VM, binds its source address, and installs trust. T/B are those closures,
    // and TF/BF are the futures they return. Keeping that work in callbacks lets
    // both backends share cache checks and cleanup without a second VM wrapper.
    pub(crate) async fn acquire_with_proxy<T, TF, B, BF>(
        &self,
        mode: AcquisitionMode,
        request: SandboxRequest,
        external_proxy: Option<&super::ExternalProxyConfig>,
        proxy: T,
        build: B,
        terminate: impl Future<Output = Result<()>>,
    ) -> crate::SandboxResult<Arc<H>>
    where
        T: FnOnce(State, CancellationToken) -> TF,
        TF: Future<Output = Result<P>>,
        B: FnOnce(Option<Arc<SandboxEgress<P>>>) -> BF,
        BF: Future<Output = crate::SandboxResult<H>>,
    {
        // Serialize this sandbox's acquire/terminate operations; other sandboxes
        // can acquire independently.
        let _guard = self.lock(&request.sandbox_id).await;
        let cached = self.sandboxes().get(&request.sandbox_id).map(|cached| {
            (
                cached.request.spec == request.spec && cached.request.scope == request.scope,
                cached.request.policy == request.policy
                    && cached.external_proxy.as_ref() == external_proxy,
                cached.handle.clone(),
                cached.egress.clone(),
            )
        });
        if let Some((unchanged, same_policy, handle, egress)) = cached {
            if let Some(handle) = handle
                && egress.is_open()
                && handle.is_running().await? == Some(true)
            {
                if mode != AcquisitionMode::Acquire {
                    return Err(anyhow::anyhow!(
                        "snapshot restore target already has an allocation"
                    )
                    .into());
                }
                if !unchanged {
                    return Err(anyhow::anyhow!(
                        "stop the protected sandbox before changing its configuration"
                    )
                    .into());
                }
                if !same_policy {
                    let state = self.state(&request, external_proxy);
                    let result = async { egress.proxy.update(state?, &request.policy).await }.await;
                    if let Err(error) = result {
                        egress.close();
                        return Err(error.into());
                    }
                    if let Some(cached) = self.sandboxes().get_mut(&request.sandbox_id) {
                        cached.request = request.clone();
                        cached.external_proxy = external_proxy.cloned();
                    }
                }
                return Ok(handle);
            }
            self.remove(&request.sandbox_id).await?;
        }
        if external_proxy.is_none() && !request.policy.requires_proxy() {
            return Ok(Arc::new(build(None).await?));
        }
        self.ensure_open()?;
        if request.lifecycle.idle_ttl.is_none() {
            return Err(
                anyhow::anyhow!("proxy egress requires a managed sandbox lifecycle").into(),
            );
        }
        let state = self.state(&request, external_proxy)?;
        // The proxy must exist before boot so the backend can install its
        // endpoints in the VM's network rules. It admits no source yet.
        let egress = Arc::new(SandboxEgress {
            proxy: proxy(state, self.closed.child_token()).await?,
            ca_path: format!("/tmp/exo-egress-{}.pem", uuid::Uuid::new_v4().simple()),
        });
        {
            let mut sandboxes = self.sandboxes();
            self.ensure_open()?;
            // Register before boot: shutdown must also close proxies belonging
            // to acquisitions that are still in flight.
            sandboxes.insert(
                request.sandbox_id.clone(),
                CachedSandbox {
                    external_proxy: external_proxy.cloned(),
                    request: request.clone(),
                    handle: None,
                    egress: egress.clone(),
                },
            );
        }
        let mut built = false;
        let result: crate::SandboxResult<_> = async {
            let handle = Arc::new(build(Some(egress.clone())).await?);
            built = true;
            let mut sandboxes = self.sandboxes();
            self.ensure_open()?;
            sandboxes
                .get_mut(&request.sandbox_id)
                .expect("acquiring sandbox remains registered")
                .handle = Some(handle.clone());
            Ok(handle)
        }
        .await;
        if let Err(error) = &result {
            self.sandboxes().remove(&request.sandbox_id);
            egress.close();
            if let Err(cleanup) = egress.proxy.shutdown().await {
                tracing::warn!(sandbox_id = %request.sandbox_id, %cleanup, "egress cleanup after failed acquisition");
            }
            let invalid_request = matches!(
                error.failure(),
                Some(crate::SandboxFailure::InvalidRequest { .. })
            );
            if (built || (mode == AcquisitionMode::Acquire && !invalid_request))
                && let Err(cleanup) = terminate.await
            {
                tracing::warn!(sandbox_id = %request.sandbox_id, %cleanup, "sandbox cleanup after failed acquisition");
            }
        }
        result
    }

    async fn remove(&self, id: &str) -> Result<()> {
        let cached = self.sandboxes().remove(id);
        if let Some(cached) = cached {
            cached.egress.close();
            cached.egress.proxy.shutdown().await?;
        }
        Ok(())
    }

    pub(crate) async fn terminate<F: Future<Output = Result<()>>>(
        &self,
        id: &str,
        terminate: F,
    ) -> Result<()> {
        let _guard = self.lock(id).await;
        self.remove(id).await?;
        terminate.await
    }

    #[cfg(feature = "firecracker")]
    pub(crate) async fn suspend<T>(
        &self,
        id: &str,
        suspend: impl Future<Output = crate::SandboxResult<T>>,
    ) -> crate::SandboxResult<T> {
        let _guard = self.lock(id).await;
        let result = suspend.await?;
        if let Err(error) = self.remove(id).await {
            tracing::warn!(sandbox_id = %id, %error, "egress cleanup after suspension failed");
        }
        Ok(result)
    }

    pub(crate) fn shutdown(&self) {
        self.closed.cancel();
        let sandboxes = std::mem::take(&mut *self.sandboxes());
        for cached in sandboxes.into_values() {
            cached.egress.close();
        }
    }
}

#[cfg(any(feature = "firecracker", test))]
impl<H: ManagedSandboxHandle + 'static> EgressRuntime<H> {
    pub(crate) async fn acquire<T, TF, B, BF>(
        &self,
        mode: AcquisitionMode,
        request: SandboxRequest,
        external_proxy: Option<&super::ExternalProxyConfig>,
        transport: T,
        build: B,
        terminate: impl Future<Output = Result<()>>,
    ) -> crate::SandboxResult<Arc<H>>
    where
        T: FnOnce(crate::SandboxNetworkPolicy) -> TF,
        TF: Future<Output = Result<Arc<dyn EgressTransport>>>,
        B: FnOnce(Option<Arc<SandboxEgress>>) -> BF,
        BF: Future<Output = crate::SandboxResult<H>>,
    {
        let policy = request.policy.networking.clone();
        self.acquire_with_proxy(
            mode,
            request,
            external_proxy,
            |state, cancel| async move {
                EgressProxy::start_with_transport(transport(policy).await?, state, cancel).await
            },
            build,
            terminate,
        )
        .await
    }
}

impl<H, P> Drop for EgressRuntime<H, P> {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::egress::PublicUpstreamResolver;
    use crate::{SandboxLifecycleConfig, SandboxNetworkPolicy, SandboxResult, SandboxSpec};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Handle(Option<bool>);

    #[async_trait]
    impl ManagedSandboxHandle for Handle {
        fn id(&self) -> &str {
            "test"
        }
        async fn is_running(&self) -> Result<Option<bool>> {
            Ok(self.0)
        }
        async fn exec(&self, _command: &SandboxCommand) -> Result<crate::SandboxCommandOutput> {
            unreachable!()
        }
        async fn start_process(
            &self,
            _command: &SandboxCommand,
        ) -> Result<crate::SandboxProcessParts> {
            unreachable!()
        }
        async fn stop(&self) -> Result<()> {
            unreachable!()
        }
        async fn detach(&self) -> Result<crate::SandboxAttachment> {
            unreachable!()
        }
        async fn snapshot(
            &self,
            _kind: crate::SnapshotKind,
        ) -> SandboxResult<crate::SnapshotPayload> {
            unreachable!()
        }
    }

    #[derive(Default)]
    struct Transport {
        closed: AtomicBool,
        shutdown_completed: AtomicBool,
        fail_shutdown: AtomicBool,
        policy: Mutex<Option<crate::EgressPolicy>>,
    }

    #[async_trait]
    impl EgressTransport for Transport {
        async fn update_policy(&self, policy: &crate::EgressPolicy) -> Result<()> {
            *self.policy.lock().unwrap() = Some(policy.clone());
            Ok(())
        }
        fn endpoints(&self) -> crate::SandboxEgressProxy {
            crate::SandboxEgressProxy {
                http: "192.0.2.1:80".parse().unwrap(),
                https: "192.0.2.1:443".parse().unwrap(),
                dns: "192.0.2.1:53".parse().unwrap(),
            }
        }
        async fn bind_source(&self, _source: Ipv4Addr) -> Result<()> {
            Ok(())
        }
        async fn accept(&self, _tls: bool) -> Result<crate::BoxSandboxTcpStream> {
            std::future::pending().await
        }
        async fn shutdown(&self) -> Result<()> {
            self.close();
            tokio::task::yield_now().await;
            self.shutdown_completed.store(true, Ordering::SeqCst);
            anyhow::ensure!(
                !self.fail_shutdown.load(Ordering::SeqCst),
                "proxy shutdown failed"
            );
            Ok(())
        }
        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }
        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    fn request(id: &str) -> SandboxRequest {
        SandboxRequest {
            policy: SandboxNetworkPolicy::Limited {
                allowed_hosts: vec!["api.test".into()],
            }
            .into(),
            sandbox_id: id.into(),
            scope: crate::ResourceScope::Global,
            provider_state: None,
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: "test".into(),
                resources: Default::default(),
                mounts: vec![],
                durable_file_systems: vec![],
                default_workdir: "/tmp".into(),
            },
            lifecycle: SandboxLifecycleConfig {
                idle_ttl: Some(Duration::from_secs(60)),
            },
        }
    }

    #[cfg(feature = "firecracker")]
    #[tokio::test]
    async fn reacquire_updates_permissions_without_replacing_the_allocation() -> Result<()> {
        let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
        let transport = Arc::new(Transport::default());
        let initial = request("one");
        let spec_hash = crate::sandbox::sandbox_spec_hash(&initial.spec);
        let handle = runtime
            .acquire(
                AcquisitionMode::Acquire,
                initial.clone(),
                None,
                |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
                |_| async { Ok(Handle(Some(true))) },
                async { panic!("must not terminate") },
            )
            .await?;
        let ca = runtime
            .sandboxes()
            .get("one")
            .unwrap()
            .egress
            .proxy
            .ca_pem()
            .to_owned();
        for networking in [
            SandboxNetworkPolicy::Disabled,
            SandboxNetworkPolicy::Limited {
                allowed_hosts: vec!["other.test".into()],
            },
            SandboxNetworkPolicy::Unrestricted,
        ] {
            let mut next = initial.clone();
            next.policy = networking.into();
            assert_eq!(crate::sandbox::sandbox_spec_hash(&next.spec), spec_hash);
            let current = runtime
                .acquire(
                    AcquisitionMode::Acquire,
                    next.clone(),
                    None,
                    |_| async { panic!("must keep transport") },
                    |_| async { panic!("must keep VM") },
                    async { panic!("must not terminate") },
                )
                .await?;
            assert!(Arc::ptr_eq(&handle, &current));
            assert_eq!(
                transport.policy.lock().unwrap().as_ref(),
                Some(&next.policy)
            );
            assert_eq!(
                runtime
                    .sandboxes()
                    .get("one")
                    .unwrap()
                    .egress
                    .proxy
                    .ca_pem(),
                ca
            );
        }
        runtime.shutdown();
        Ok(())
    }

    #[cfg(feature = "firecracker")]
    #[tokio::test]
    async fn restore_rejects_a_live_cached_allocation_without_mutating_it() -> Result<()> {
        let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
        let transport = Arc::new(Transport::default());
        runtime
            .acquire(
                AcquisitionMode::Acquire,
                request("one"),
                None,
                |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
                |_| async { Ok(Handle(Some(true))) },
                async { panic!("successful acquisition must not terminate") },
            )
            .await?;
        let result = runtime
            .acquire(
                AcquisitionMode::Restore,
                request("one"),
                None,
                |_| async { panic!("restore must not replace the existing proxy") },
                |_| async { panic!("restore must not overwrite the existing VM") },
                async { panic!("rejected restore must not terminate the existing VM") },
            )
            .await;
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("already has an allocation")
        );
        assert!(!transport.is_closed());
        assert_eq!(runtime.sandboxes().len(), 1);
        runtime.shutdown();
        Ok(())
    }

    #[cfg(feature = "firecracker")]
    #[tokio::test]
    async fn restore_cleanup_only_terminates_a_successfully_built_target() -> Result<()> {
        for fail_build in [true, false] {
            let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
            let transport = Arc::new(Transport::default());
            let terminated = AtomicBool::new(false);
            let result = runtime
                .acquire(
                    AcquisitionMode::Restore,
                    request("one"),
                    None,
                    |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
                    |_| async {
                        if fail_build {
                            return Err(anyhow::anyhow!("target already allocated").into());
                        }
                        runtime.shutdown();
                        Ok(Handle(Some(true)))
                    },
                    async {
                        assert!(
                            !fail_build,
                            "rejected restore must preserve the existing VM"
                        );
                        assert!(transport.shutdown_completed.load(Ordering::SeqCst));
                        terminated.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await;
            let error = result.err().unwrap().to_string();
            assert_eq!(
                error,
                if fail_build {
                    "target already allocated"
                } else {
                    "sandbox egress runtime is shut down"
                }
            );
            assert_eq!(terminated.load(Ordering::SeqCst), !fail_build);
            assert!(transport.shutdown_completed.load(Ordering::SeqCst));
            assert!(runtime.sandboxes().is_empty());
        }
        Ok(())
    }

    #[cfg(feature = "firecracker")]
    #[tokio::test]
    async fn suspension_preserves_egress_on_failure_and_closes_it_after_success() -> Result<()> {
        let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
        let transport = Arc::new(Transport::default());
        runtime
            .acquire(
                AcquisitionMode::Acquire,
                request("one"),
                None,
                |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
                |_| async { Ok(Handle(Some(true))) },
                async { panic!("successful acquisition must not terminate") },
            )
            .await?;
        let failure = runtime
            .suspend("one", async {
                Err::<(), crate::SandboxError>(anyhow::anyhow!("capture failed").into())
            })
            .await;
        assert!(failure.is_err());
        assert!(!transport.is_closed());
        assert_eq!(runtime.sandboxes().len(), 1);
        transport.fail_shutdown.store(true, Ordering::SeqCst);
        assert_eq!(runtime.suspend("one", async { Ok(42) }).await?, 42);
        assert!(transport.shutdown_completed.load(Ordering::SeqCst));
        assert!(runtime.sandboxes().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn acquisition_preserves_typed_capacity_errors() -> Result<()> {
        let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
        let transport = Arc::new(Transport::default());
        let terminated = AtomicBool::new(false);
        let error = runtime
            .acquire(
                AcquisitionMode::Acquire,
                request("capacity"),
                None,
                |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
                |_| async {
                    Err(crate::SandboxFailure::VmCapacityExhausted {
                        limit: 2,
                        occupied: 2,
                    }
                    .into())
                },
                async {
                    terminated.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
            .err()
            .expect("capacity rejection");
        assert!(matches!(
            error,
            crate::SandboxError::Failure {
                failure: crate::SandboxFailure::VmCapacityExhausted {
                    limit: 2,
                    occupied: 2
                },
                ..
            }
        ));
        assert!(terminated.load(Ordering::SeqCst));
        assert!(runtime.sandboxes().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn rejected_acquisition_closes_proxy_and_preserves_existing_vm() -> Result<()> {
        let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
        let transport = Arc::new(Transport::default());
        let failure = crate::SandboxFailure::InvalidRequest {
            message: "workspace growth requires a checkpoint restore".into(),
        };
        let result = runtime
            .acquire(
                AcquisitionMode::Acquire,
                request("one"),
                None,
                |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
                |_| async { Err(failure.clone().into()) },
                async { panic!("a rejected request must leave the existing VM alone") },
            )
            .await;
        assert_eq!(result.err().unwrap().failure(), Some(&failure));
        assert!(transport.shutdown_completed.load(Ordering::SeqCst));
        assert!(runtime.sandboxes().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn failed_acquisition_terminates_the_vm_and_preserves_the_original_error() -> Result<()> {
        for fail_termination in [false, true] {
            let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
            let transport = Arc::new(Transport::default());
            let running = AtomicBool::new(false);
            let result = runtime
                .acquire(
                    AcquisitionMode::Acquire,
                    request("one"),
                    None,
                    |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
                    |_| async {
                        running.store(true, Ordering::SeqCst);
                        Err(anyhow::anyhow!("TLS trust preparation failed").into())
                    },
                    async {
                        assert!(transport.shutdown_completed.load(Ordering::SeqCst));
                        assert!(runtime.sandboxes().is_empty());
                        assert!(running.swap(false, Ordering::SeqCst));
                        tokio::task::yield_now().await;
                        ensure!(!fail_termination, "VM cleanup failed");
                        Ok(())
                    },
                )
                .await;
            assert_eq!(
                result.err().unwrap().to_string(),
                "TLS trust preparation failed"
            );
            assert!(!running.load(Ordering::SeqCst));
            assert!(transport.is_closed());
            assert!(runtime.sandboxes().is_empty());
            let replacement = Arc::new(Transport::default());
            runtime
                .acquire(
                    AcquisitionMode::Acquire,
                    request("one"),
                    None,
                    |_| async { Ok(replacement.clone() as Arc<dyn EgressTransport>) },
                    |_| async { Ok(Handle(Some(true))) },
                    async { panic!("successful acquisition must not terminate the sandbox") },
                )
                .await?;
            assert!(!replacement.is_closed());
            runtime.shutdown();
        }
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_closes_proxies_while_acquisition_is_pending() -> Result<()> {
        let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
        let transport = Arc::new(Transport::default());
        let terminated = AtomicBool::new(false);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let acquiring = runtime.acquire(
            AcquisitionMode::Acquire,
            request("one"),
            None,
            |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
            |_| async {
                started.send(()).unwrap();
                released.await.map_err(anyhow::Error::from)?;
                Ok(Handle(Some(true)))
            },
            async {
                assert!(transport.shutdown_completed.load(Ordering::SeqCst));
                terminated.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        let shutdown = async {
            ready.await.unwrap();
            runtime.shutdown();
            assert!(transport.closed.load(Ordering::SeqCst));
            assert!(runtime.sandboxes.lock().unwrap().is_empty());
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(acquiring, shutdown);
        assert!(result.err().unwrap().to_string().contains("shut down"));
        assert!(terminated.load(Ordering::SeqCst));
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_during_transport_creation_prevents_late_registration() -> Result<()> {
        let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
        let transport = Arc::new(Transport::default());
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let acquiring = runtime.acquire(
            AcquisitionMode::Acquire,
            request("one"),
            None,
            |_| async {
                started.send(()).unwrap();
                released.await?;
                Ok(transport.clone() as Arc<dyn EgressTransport>)
            },
            |_| async { panic!("closed runtime must not start a sandbox") },
            async { panic!("no sandbox was allocated") },
        );
        let shutdown = async {
            ready.await.unwrap();
            runtime.shutdown();
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(acquiring, shutdown);
        assert!(result.err().unwrap().to_string().contains("shut down"));
        assert!(transport.closed.load(Ordering::SeqCst));
        assert!(runtime.sandboxes.lock().unwrap().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn termination_waits_for_acquisition_and_removes_cached_state() -> Result<()> {
        let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
        let transport = Arc::new(Transport::default());
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let acquiring = runtime.acquire(
            AcquisitionMode::Acquire,
            request("one"),
            None,
            |_| async { Ok(transport.clone() as Arc<dyn EgressTransport>) },
            |_| async {
                started.send(()).unwrap();
                released.await.map_err(anyhow::Error::from)?;
                Ok(Handle(Some(true)))
            },
            async { panic!("successful acquisition must not terminate the sandbox") },
        );
        let terminating = async {
            ready.await?;
            let terminate = runtime.terminate("one", async { Ok(()) });
            tokio::pin!(terminate);
            assert!(futures::poll!(&mut terminate).is_pending());
            assert!(!transport.closed.load(Ordering::SeqCst));
            release.send(()).unwrap();
            terminate.await
        };
        let (handle, terminated) = tokio::join!(acquiring, terminating);
        handle?;
        terminated?;
        assert!(transport.closed.load(Ordering::SeqCst));
        assert!(runtime.sandboxes.lock().unwrap().is_empty());
        for i in 0..20 {
            runtime.terminate(&i.to_string(), async { Ok(()) }).await?;
        }
        assert_eq!(runtime.locks.lock().unwrap().len(), 1);
        Ok(())
    }
    #[tokio::test]
    async fn dead_or_unknown_handle_does_not_prevent_configuration_changes() -> Result<()> {
        for running in [Some(false), None] {
            let runtime = EgressRuntime::<Handle>::new(None, Arc::new(PublicUpstreamResolver));
            let old = Arc::new(Transport::default());
            let retained = runtime
                .acquire(
                    AcquisitionMode::Acquire,
                    request("one"),
                    None,
                    |_| async { Ok(old.clone() as Arc<dyn EgressTransport>) },
                    |_| async { Ok(Handle(running)) },
                    async { panic!("successful acquisition must not terminate the sandbox") },
                )
                .await?;
            let mut changed = request("one");
            changed.spec.image = "new-image".into();
            let new = Arc::new(Transport::default());
            let replacement = runtime
                .acquire(
                    AcquisitionMode::Acquire,
                    changed,
                    None,
                    |_| async {
                        assert!(old.shutdown_completed.load(Ordering::SeqCst));
                        Ok(new.clone() as Arc<dyn EgressTransport>)
                    },
                    |_| async { Ok(Handle(Some(true))) },
                    async { panic!("successful acquisition must not terminate the sandbox") },
                )
                .await?;
            assert!(!Arc::ptr_eq(&retained, &replacement));
            assert!(old.is_closed());
            assert!(!new.is_closed());
            runtime.shutdown();
        }
        Ok(())
    }
}
