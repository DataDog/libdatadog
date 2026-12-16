// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Name resolution for the hyper connector.
//!
//! On Unix, names are resolved with hickory rather than libc's `getaddrinfo`. glibc's
//! `getaddrinfo` takes process-global locks, such as the one in `__check_pf`, and hyper-util's
//! default resolver calls it on a tokio blocking-pool thread. A process forking while that thread
//! is inside `getaddrinfo` leaves the child with the lock held by a thread that does not exist
//! there, so the child's next lookup hangs forever. Windows has no fork and keeps the system
//! resolver.

use hyper_util::client::legacy::connect;

#[cfg(unix)]
type Resolver = hickory::HickoryResolver;
#[cfg(not(unix))]
type Resolver = connect::dns::GaiResolver;

pub(crate) type HttpConnector = connect::HttpConnector<Resolver>;

pub(crate) fn new_http_connector() -> HttpConnector {
    #[cfg(unix)]
    let resolver = hickory::HickoryResolver;
    #[cfg(not(unix))]
    let resolver = connect::dns::GaiResolver::new();
    connect::HttpConnector::new_with_resolver(resolver)
}

#[cfg(unix)]
mod hickory {
    use alloc::vec;
    use core::net::{Ipv4Addr, SocketAddr};
    use core::task::{Context, Poll};

    use futures::FutureExt;
    use futures::future::BoxFuture;
    use hickory_resolver::config::{LookupIpStrategy, NameServerConfigGroup, ResolverConfig};
    use hickory_resolver::name_server::TokioConnectionProvider;
    use hickory_resolver::{ResolveError, TokioResolver};
    use hyper_util::client::legacy::connect::dns::Name;

    /// Resolves each name with a new hickory resolver.
    ///
    /// Nothing is shared between lookups: a resolver kept across a fork could hold locks or
    /// connection tasks owned by a runtime that does not exist in the child. Building one reads
    /// `/etc/resolv.conf` and `/etc/hosts`, which is cheap next to the connection it is for, and
    /// picks up changes to them as glibc does.
    #[derive(Clone)]
    pub struct HickoryResolver;

    impl tower_service::Service<Name> for HickoryResolver {
        type Response = vec::IntoIter<SocketAddr>;
        type Error = ResolveError;
        type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, name: Name) -> Self::Future {
            async move {
                let lookup = new_resolver().lookup_ip(name.as_str()).await?;
                // HttpConnector replaces the port with the one of the URI.
                let addrs: Vec<SocketAddr> =
                    lookup.iter().map(|ip| SocketAddr::new(ip, 0)).collect();
                Ok(addrs.into_iter())
            }
            .boxed()
        }
    }

    fn new_resolver() -> TokioResolver {
        let mut builder = TokioResolver::builder_tokio().unwrap_or_else(|_| {
            // Like glibc, fall back to the name server on the local machine when
            // /etc/resolv.conf is missing or lists none, rather than to hickory's default of
            // public resolvers.
            let name_servers =
                NameServerConfigGroup::from_ips_clear(&[Ipv4Addr::LOCALHOST.into()], 53, false);
            TokioResolver::builder_with_config(
                ResolverConfig::from_parts(None, vec![], name_servers),
                TokioConnectionProvider::default(),
            )
        });
        // Query A and AAAA records like getaddrinfo with AF_UNSPEC. By default hickory only asks
        // for AAAA records when there is no A record.
        builder.options_mut().ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
        builder.build()
    }
}
