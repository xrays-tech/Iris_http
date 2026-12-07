//! P3/P7 — proxy request pipeline (`design.md` §4.3, `plan/06-p3-forward.md`,
//! `plan/10-p7-orchestration.md`).
//!
//! [`IrisProxy`] implements Pingora's [`ProxyHttp`] for both lanes:
//! `RouteTarget::Forward` (P3) and `RouteTarget::OpenStack` (P7). The OpenStack
//! lane runs the per-site firewall ACL (`firewall.md` §3), then instance
//! discovery via the injected [`Resolver`](crate::openstack::Resolver) seam
//! (`discovery.md` §2/§7), and proxies to the floating address with a single
//! fixed-address fallback (`discovery.md` §5).
//!
//! The pure decision points — host normalisation + route lookup, forward-site
//! selection, the firewall→status mapping, the resolve-error→status mapping,
//! upstream address picking and both retry policies — are factored into free
//! functions so they can be unit tested with injected [`SharedState`].

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use pingora::{Error, ErrorType, Result};

use crate::firewall::{AclReason, AclVerdict, FirewallTable};
use crate::lb::{ForwardBackends, InstancePool, PoolPick};
use crate::openstack::{ResolveError, ResolvedInstance};
use crate::routing::{normalize_host, RouteTarget};
use crate::state::{SharedState, Snapshot};
use crate::tls::TlsSni;

/// Value advertised in the `Server` response header.
const SERVER_HEADER: &str = "iris";
/// Connect timeout applied to every upstream peer.
const UPSTREAM_CONNECT_TIMEOUT_SECS: u64 = 5;
/// Read timeout applied to every upstream peer.
const UPSTREAM_READ_TIMEOUT_SECS: u64 = 30;
/// Extra upstream attempts allowed after the first connect failure.
///
/// `1` means exactly one retry (two attempts in total) before the request fails.
pub const MAX_CONNECT_RETRIES: u32 = 1;

/// Per-request context shared across the proxy filters (`plan/02-contracts.md`).
///
/// `retries` is an internal, additive field beyond the four contract fields:
/// `fail_to_connect` needs to count connect failures per request to honour the
/// "retry once" policy without relying on Pingora's 16-retry fail-safe.
///
/// P7 adds three additive fields for the OpenStack lane: the resolved
/// floating/fixed addresses, the target port and the fixed-fallback flag so
/// `upstream_peer` can recompute the upstream per attempt.
///
/// FIX #3 adds `snapshot`: the single configuration snapshot taken once in
/// `request_filter` and reused by every later filter, so one request never sees
/// a mixture of old and new configuration.
#[derive(Debug, Default)]
pub struct Ctx {
    /// The resolved route target, if any.
    pub route: Option<RouteTarget>,
    /// The upstream address chosen for this request.
    pub upstream: Option<SocketAddr>,
    /// The resolved forward site name (or openstack site name).
    pub site: Option<String>,
    /// The OpenStack instance name (set on the OpenStack lane).
    pub instance: Option<String>,
    /// Number of upstream connect failures seen for this request.
    pub retries: u32,
    /// The addresses resolved for an OpenStack instance (P7).
    pub resolved: Option<ResolvedInstance>,
    /// The target port derived from the OpenStack host prefix (P7).
    pub openstack_port: Option<u16>,
    /// Whether the next upstream attempt must use the fixed address (P7).
    pub use_fixed: bool,
    /// The configuration snapshot this request is served from (FIX #3).
    pub snapshot: Option<Arc<Snapshot>>,
    /// The forward-lane pick made for this request (C3).
    ///
    /// Set once per request; an instance pick is **pinned** across a retry so
    /// `fail_to_connect`'s fixed-address fallback retries the *same* instance
    /// rather than re-selecting a different one. `Ctx` is per-request, so this
    /// never bleeds across requests.
    pub pool_pick: Option<PoolPick>,
    /// Upstream path rewrite for path-addressed OpenStack sites.
    ///
    /// `None` leaves the request path unchanged; `Some` replaces it (the
    /// `/{instance}_{port}` prefix has been stripped) in
    /// `upstream_request_filter`.
    pub upstream_path: Option<String>,
}

/// The forward-lane proxy application.
pub struct IrisProxy {
    /// The shared configuration/routing/pool snapshots.
    pub shared: Arc<SharedState>,
}

/// The listener flags and name of a matched route, or `None` when the host
/// matched no site. Reads the request's snapshot (FIX #3).
///
/// The name is borrowed from the snapshot's config — the caller (a pre-forward
/// guard) never needs an owned copy (OPT-2: no per-request `site.name` clone).
pub struct SiteFacts<'a> {
    /// Whether the site serves the plain-HTTP listener.
    pub http: bool,
    /// Whether the site serves the TLS listener.
    pub https: bool,
    /// The site name (borrowed from the snapshot's config).
    pub name: &'a str,
}

/// The [`SiteFacts`] for a matched route (`plan/16-review-fixes.md`).
pub fn site_facts<'a>(snapshot: &'a Snapshot, decision: &RouteDecision) -> Option<SiteFacts<'a>> {
    match decision {
        RouteDecision::Forward { site_idx, .. } => {
            snapshot
                .config
                .forward
                .get(*site_idx)
                .map(|site| SiteFacts {
                    http: site.http,
                    https: site.https,
                    name: site.name.as_str(),
                })
        }
        RouteDecision::OpenStack { site_idx, .. } => {
            snapshot
                .config
                .openstack
                .get(*site_idx)
                .map(|site| SiteFacts {
                    http: site.http,
                    https: site.https,
                    name: site.name.as_str(),
                })
        }
        RouteDecision::NotFound => None,
    }
}

/// The routing decision for a request host, after normalisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    /// A `forward` site was matched: forward to its backend pool.
    Forward {
        /// The resolved forward site name (the `lbs` map key).
        site: String,
        /// Index into [`crate::config::Config::forward`].
        site_idx: usize,
    },
    /// An OpenStack instance route was matched (implemented in P7).
    OpenStack {
        /// Index into [`crate::config::Config::openstack`].
        site_idx: usize,
        /// The instance name extracted from the host.
        instance: String,
        /// The target port extracted from the host.
        port: u16,
    },
    /// No site matched: the request must be answered with `404`.
    NotFound,
}

/// Resolve a raw request host to a [`RouteDecision`] against `snapshot`.
///
/// Host normalisation follows `config.md` §8; matching order (exact,
/// subdomain wildcard, then path-addressed base) is owned by
/// [`crate::routing::RoutingTable::lookup_request`]. This host-only helper is
/// kept for callers/tests without a path; request handling uses
/// [`decide_request`] so path-addressed sites can route and rewrite.
pub fn decide_route(snapshot: &Snapshot, raw_host: &str) -> RouteDecision {
    decide_request(snapshot, raw_host, "").0
}

/// Resolve a full request to a [`RouteDecision`] plus an optional upstream path
/// rewrite.
///
/// `raw_path` is the request-target path (never includes the query string).
/// The rewrite is `Some` only for path-addressed OpenStack sites.
pub fn decide_request(
    snapshot: &Snapshot,
    raw_host: &str,
    raw_path: &str,
) -> (RouteDecision, Option<String>) {
    let host = normalize_host(raw_host);
    match snapshot.routing.lookup_request(&host, raw_path) {
        None => (RouteDecision::NotFound, None),
        Some(matched) => match matched.target {
            RouteTarget::Forward(idx) => {
                let site = snapshot
                    .config
                    .forward
                    .get(idx)
                    .map(|site| site.name.clone());
                match site {
                    Some(site) => (
                        RouteDecision::Forward {
                            site,
                            site_idx: idx,
                        },
                        matched.upstream_path,
                    ),
                    None => (RouteDecision::NotFound, None),
                }
            }
            RouteTarget::OpenStack {
                site_idx,
                instance,
                port,
            } => (
                RouteDecision::OpenStack {
                    site_idx,
                    instance,
                    port,
                },
                matched.upstream_path,
            ),
        },
    }
}

/// Build the upstream request target from a path-addressed route.
///
/// `upstream_path` has already been validated as an origin-form path by
/// [`crate::routing::parse_instance_path`]; the downstream query string is
/// preserved verbatim.
fn rewrite_upstream_target(upstream_request: &RequestHeader, upstream_path: &str) -> String {
    match upstream_request.uri.query() {
        Some(query) => format!("{upstream_path}?{query}"),
        None => upstream_path.to_owned(),
    }
}

/// Select an upstream pick for `site` using `client` as the hash key, from the
/// request's snapshot (FIX #3, C3).
///
/// A [`ForwardBackends::Static`] site selects a dial-ready address
/// ([`PoolPick::Static`]); a [`ForwardBackends::Instance`] site selects an
/// instance (or a literal address in a mixed pool) to resolve at request time.
pub fn select_backend(snapshot: &Snapshot, site: &str, client: Option<IpAddr>) -> Option<PoolPick> {
    match snapshot.lbs.get(site)?.as_ref() {
        ForwardBackends::Static(lb) => lb.select(client).map(PoolPick::Static),
        ForwardBackends::Instance(pool) => pool.select(client),
    }
}

/// A selected pool pick plus, for an instance pick, the pool's cached
/// resolution fetched in the same lock scope (OPT-3).
struct ResolvedPick {
    /// The selected entry.
    pick: PoolPick,
    /// The selected instance's cached resolution, when the pool had one.
    cached: Option<ResolvedInstance>,
}

/// Select a backend for `site` and, for an instance pool, return the selected
/// instance's cached resolution from the **same** lock scope (OPT-3).
///
/// This is the one-lock steady-state selection the forward instance path uses;
/// it is behaviourally identical to [`select_backend`] plus a follow-up
/// [`InstancePool::resolved`], but takes the pool lock once. A `None` result
/// means no healthy, enabled upstream exists (a request-time `502`).
fn select_pick(snapshot: &Snapshot, site: &str, client: Option<IpAddr>) -> Option<ResolvedPick> {
    match snapshot.lbs.get(site)?.as_ref() {
        ForwardBackends::Static(lb) => lb.select(client).map(|addr| ResolvedPick {
            pick: PoolPick::Static(addr),
            cached: None,
        }),
        ForwardBackends::Instance(pool) => {
            let outcome = pool.pick(client);
            outcome.pick.map(|pick| ResolvedPick {
                pick,
                cached: outcome.cached,
            })
        }
    }
}

/// The instance pool for forward site `site`, if it is an instance pool.
fn instance_pool<'a>(snapshot: &'a Snapshot, site: &str) -> Option<&'a InstancePool> {
    match snapshot.lbs.get(site).map(Arc::as_ref)? {
        ForwardBackends::Instance(pool) => Some(pool.as_ref()),
        ForwardBackends::Static(_) => None,
    }
}

/// Resolve `instance` for a forward site through its env's shared resolver.
///
/// Returns `None` on any resolution failure (a forward site's backends are an
/// upstream promise, so every failure becomes a request-time `502`).
async fn resolve_forward_instance(
    snapshot: &Snapshot,
    site: &str,
    instance: &str,
) -> Option<ResolvedInstance> {
    let env_name = snapshot
        .config
        .forward
        .iter()
        .find(|candidate| candidate.name == site)
        .and_then(|candidate| candidate.openstack_env.as_deref());
    let resolver = env_name
        .and_then(|env| snapshot.resolvers.get(env))
        .cloned()?;
    match resolver.resolve(instance).await {
        Ok(resolved) => Some(resolved),
        Err(err) => {
            tracing::warn!(
                site = %site,
                instance = %instance,
                error = %err,
                "forward instance resolution failed; answering 502"
            );
            None
        }
    }
}

/// The resolved floating/fixed addresses for a forward instance pick: the
/// pool's cached latest resolution, else an on-the-fly resolve (which still
/// hits the env resolver's cache).
pub async fn resolve_instance_pick(
    snapshot: &Snapshot,
    site: &str,
    instance: &str,
) -> Option<ResolvedInstance> {
    match instance_pool(snapshot, site).and_then(|pool| pool.resolved(instance)) {
        Some(cached) => Some(cached),
        None => resolve_forward_instance(snapshot, site, instance).await,
    }
}

/// The upstream `{ip}:{port}` for a forward instance pick.
///
/// `use_fixed` selects the fixed address for the single fallback retry. Returns
/// `None` when the instance cannot be resolved or has no usable address.
pub async fn pick_instance_upstream(
    snapshot: &Snapshot,
    site: &str,
    instance: &str,
    port: u16,
    use_fixed: bool,
) -> Option<SocketAddr> {
    let resolved = resolve_instance_pick(snapshot, site, instance).await?;
    pick_upstream(&resolved, port, use_fixed)
}

/// Whether a forward instance pick should retry once against its fixed address.
///
/// Only an instance pick with a distinct fixed address qualifies; the retry
/// reuses the *same* pick (never re-selects).
pub fn instance_fallback(
    pick: Option<&PoolPick>,
    resolved: Option<&ResolvedInstance>,
    retries: u32,
) -> bool {
    matches!(pick, Some(PoolPick::Instance { .. }))
        && resolved
            .map(|resolved| should_fallback_to_fixed(resolved, retries))
            .unwrap_or(false)
}

/// The pick to reuse on a retry (C3).
///
/// An instance pick is pinned so a retry can never land on a different
/// instance; static picks return `None` here, so a static site keeps
/// re-selecting across retries (unchanged P3 behaviour).
pub fn reuse_pick(existing: &Option<PoolPick>, retries: u32) -> Option<PoolPick> {
    match existing {
        Some(pick @ PoolPick::Instance { .. }) if retries > 0 => Some(pick.clone()),
        _ => None,
    }
}

/// Whether another upstream attempt is allowed after `failures` connect
/// failures, given `max_retries` extra attempts.
pub fn should_retry_connect(failures: u32, max_retries: u32) -> bool {
    failures <= max_retries
}

/// Whether a TLS-terminated request must be refused with `421 Misdirected
/// Request`.
///
/// Only called for requests that arrived over TLS *and* matched a configured
/// site (`plan/07` §421 semantics):
/// * a site that does not serve HTTPS (`https == false`) is unreachable on the
///   TLS listener, and
/// * a site that does serve HTTPS is only valid when it owns the certificate
///   the SNI selected (`same_site_as_sni`).
pub fn should_421(site_https: bool, same_site_as_sni: bool) -> bool {
    !site_https || !same_site_as_sni
}

/// Whether a request that arrived on a listener may be served by a site with
/// the given plain-HTTP flag (`plan/16-review-fixes.md` FIX #1).
///
/// A TLS-arrived request (`is_tls == true`) is never gated by the HTTP flag —
/// the 443 side is owned by the [`should_421`] misdirection guard. On the
/// plain-HTTP listener a site only serves the request when it declares
/// `http: true`, so an HTTPS-only site can never be downgraded to cleartext.
pub fn should_serve_http(site_http: bool, is_tls: bool) -> bool {
    is_tls || site_http
}

/// The pre-forward guard verdict for a matched route: `Some(status)` when the
/// request must be answered before forwarding, `None` to continue.
///
/// * TLS + an `https:false` site, or a site whose certificate the SNI did not
///   select → `421 Misdirected Request`.
/// * plain HTTP + an `http:false` site → `404` (mirror of the 421 guard: the
///   site is unreachable on the cleartext listener).
pub fn preforward_status(
    is_tls: bool,
    same_site_as_sni: bool,
    facts: &SiteFacts<'_>,
) -> Option<u16> {
    if is_tls {
        should_421(facts.https, same_site_as_sni).then_some(421)
    } else if should_serve_http(facts.http, false) {
        None
    } else {
        Some(404)
    }
}

/// Map a per-site firewall evaluation to an outbound HTTP status (P7).
///
/// * `site_has_firewall == false` → `None`: no ACL checks run. Since P16 every
///   openstack site has a required `firewall_dir`, so production always passes
///   `true`; the parameter is retained for the pure-function tests.
/// * the site has a firewall and the ACL allows → `None` (proceed).
/// * the ACL denies → `Some(403)`: the uniform, detail-free rejection
///   (`firewall.md` §3/§6).
/// * the site has a firewall but no table was loaded → `Some(403)` (fail
///   closed; an internal inconsistency — a successful build always has one).
pub fn firewall_verdict_to_http(
    firewall: Option<&FirewallTable>,
    instance: &str,
    port: u16,
    client: IpAddr,
    site_has_firewall: bool,
) -> Option<u16> {
    if !site_has_firewall {
        return None;
    }
    match firewall {
        Some(table) => match table.check(instance, port, client) {
            AclVerdict::Allow => None,
            AclVerdict::Deny(_) => Some(403),
        },
        None => Some(403),
    }
}

/// The metric label for a firewall denial, or `None` when the request is not
/// denied (`firewall_denied_total{reason}` wiring, P8).
///
/// Mirrors [`firewall_verdict_to_http`]'s decision order exactly so the metric
/// and the HTTP status can never disagree.
pub fn firewall_denial_reason(
    firewall: Option<&FirewallTable>,
    instance: &str,
    port: u16,
    client: IpAddr,
    site_has_firewall: bool,
) -> Option<&'static str> {
    if !site_has_firewall {
        return None;
    }
    match firewall {
        Some(table) => match table.check(instance, port, client) {
            AclVerdict::Allow => None,
            AclVerdict::Deny(reason) => Some(match reason {
                AclReason::NoRole => "no_role",
                AclReason::PortNotAllowed(_) => "port_not_allowed",
                AclReason::Blacklisted(_) => "blacklisted",
                AclReason::NotWhitelisted(_) => "not_whitelisted",
            }),
        },
        None => Some("no_table"),
    }
}

/// Map a discovery failure to an outbound HTTP status (`discovery.md` §7).
///
/// `NotFound` → `404`; `AuthFailed` / `DiscoveryUnavailable` / `NoAddress` →
/// `502`.
pub fn resolve_error_to_status(err: &ResolveError) -> u16 {
    match err {
        ResolveError::NotFound => 404,
        ResolveError::AuthFailed
        | ResolveError::DiscoveryUnavailable(_)
        | ResolveError::NoAddress => 502,
    }
}

/// Pick the upstream `{ip}:{port}` for an OpenStack instance.
///
/// The first attempt uses the primary address (floating, else fixed); the
/// fallback attempt (`use_fixed`) uses the fixed address. Returns `None` when
/// the requested address is absent (`discovery.md` §5).
pub fn pick_upstream(
    instance: &ResolvedInstance,
    port: u16,
    use_fixed: bool,
) -> Option<SocketAddr> {
    let ip = if use_fixed {
        instance.fixed
    } else {
        instance.primary()
    };
    ip.map(|ip| SocketAddr::new(ip, port))
}

/// Whether an OpenStack request should fall back to the fixed address after
/// `failures` connect failures (`discovery.md` §5).
///
/// A fallback is possible only when the instance has a distinct fixed address
/// to try (i.e. not fixed-only, not floating-only, and floating ≠ fixed), and
/// only within the single-retry budget.
pub fn should_fallback_to_fixed(resolved: &ResolvedInstance, failures: u32) -> bool {
    failures <= MAX_CONNECT_RETRIES
        && resolved.floating.is_some()
        && resolved.fixed.is_some()
        && resolved.floating != resolved.fixed
}

/// The outcome of the OpenStack gate for one request (P7 orchestration).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenStackOutcome {
    /// Reject with the given HTTP status (403 / 404 / 502).
    Deny(u16),
    /// Proceed to the upstream with the resolved addresses.
    Serve {
        /// The openstack site name (the `resolvers`/`firewall` map key).
        site: String,
        /// The target port from the host prefix.
        port: u16,
        /// The resolved floating/fixed addresses.
        resolved: ResolvedInstance,
    },
}

/// Run the OpenStack orchestration for one request: firewall ACL, then instance
/// discovery (`plan/10` §目标).
///
/// This is the injectable seam used by `request_filter`: it reads the firewall
/// table and [`Resolver`](crate::openstack::Resolver) from `snapshot` (FIX #3),
/// so unit tests exercise the real mapping with a fake resolver and a real
/// firewall table.
pub async fn openstack_gate(
    snapshot: &Snapshot,
    site_idx: usize,
    instance: &str,
    port: u16,
    client: Option<IpAddr>,
) -> OpenStackOutcome {
    let Some(site) = snapshot.config.openstack.get(site_idx) else {
        // A routing table entry that no longer maps to a site: treat as no
        // such route target.
        return OpenStackOutcome::Deny(404);
    };
    let site_name = site.name.clone();
    // Every openstack site carries a required `firewall_dir` (P16), so the ACL
    // always applies; `firewall_verdict_to_http` receives `true`.
    let has_firewall = true;

    // Firewall ACL first: a denial must not reach discovery (`firewall.md` §1).
    let table = snapshot
        .firewall
        .get(&site_name)
        .map(|table| table.as_ref());
    let status = match client {
        Some(ip) => {
            let verdict = firewall_verdict_to_http(table, instance, port, ip, has_firewall);
            if verdict == Some(403) {
                if let Some(reason) =
                    firewall_denial_reason(table, instance, port, ip, has_firewall)
                {
                    crate::reload::record_firewall_denied(reason);
                }
            }
            verdict
        }
        // With a firewall configured but no client address (e.g. a unix
        // socket), fail closed.
        None if has_firewall => {
            crate::reload::record_firewall_denied("no_client");
            Some(403)
        }
        None => None,
    };
    if let Some(code) = status {
        tracing::warn!(
            site = %site_name,
            instance = %instance,
            port,
            status = code,
            "openstack ACL denied request"
        );
        return OpenStackOutcome::Deny(code);
    }

    // Resolvers are keyed by the site's referenced environment (C3).
    let Some(resolver) = snapshot.resolvers.get(&site.openstack_env).cloned() else {
        tracing::error!(
            site = %site_name,
            env = %site.openstack_env,
            "no resolver configured for openstack site's environment"
        );
        return OpenStackOutcome::Deny(502);
    };

    match resolver.resolve(instance).await {
        Ok(resolved) => OpenStackOutcome::Serve {
            site: site_name,
            port,
            resolved,
        },
        Err(err) => {
            let status = resolve_error_to_status(&err);
            tracing::warn!(
                site = %site_name,
                instance = %instance,
                error = %err,
                status,
                "openstack instance resolution failed"
            );
            OpenStackOutcome::Deny(status)
        }
    }
}

/// The TLS SNI of the current connection, or `None` for a plain-HTTP request.
///
/// [`SniCertSource`](crate::tls::SniCertSource) attaches the SNI to the
/// connection digest's TLS extension; its presence also marks the request as
/// having arrived over TLS.
fn tls_sni(session: &Session) -> Option<String> {
    let digest = session.as_downstream().digest()?;
    let ssl = digest.ssl_digest.as_ref()?;
    ssl.extension
        .get::<TlsSni>()
        .map(|sni| sni.as_str().to_owned())
}

/// The downstream client IP, if the session exposes one.
fn client_ip(session: &Session) -> Option<IpAddr> {
    session
        .as_downstream()
        .client_addr()
        .and_then(|addr| addr.as_inet())
        .map(|addr| addr.ip())
}

/// The request authority (the caller normalises it).
///
/// HTTP/1.x carries it in the `Host` header; HTTP/2 carries it in the request
/// URI (`:authority`) with no `Host` header, so that is the fallback.
fn request_host(session: &Session) -> String {
    let req = session.as_downstream().req_header();
    if let Some(host) = req
        .headers
        .get("host")
        .and_then(|value| value.to_str().ok())
    {
        return host.to_owned();
    }
    req.uri
        .authority()
        .map(|authority| authority.as_str().to_owned())
        .unwrap_or_default()
}

/// The request-target path (never the query string).
fn request_path(session: &Session) -> String {
    session.as_downstream().req_header().uri.path().to_owned()
}

/// Insert a response header, logging (never panicking) on failure.
fn set_header(response: &mut ResponseHeader, name: &'static str, value: &'static str) {
    if let Err(err) = response.insert_header(name, value) {
        tracing::debug!(header = name, error = %err, "failed to set response header");
    }
}

#[async_trait]
impl ProxyHttp for IrisProxy {
    type CTX = Ctx;

    fn new_ctx(&self) -> Ctx {
        Ctx::default()
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Ctx) -> Result<bool> {
        // One snapshot for the whole request (FIX #3): routing, the 421 cert
        // check, the firewall table, the resolver and upstream selection all
        // read this same value, so a reload can never be observed half-applied.
        let snapshot = self.shared.snapshot();
        let host = request_host(session);
        let path = request_path(session);
        let (decision, upstream_path) = decide_request(&snapshot, &host, &path);
        let sni = tls_sni(session);
        let facts = site_facts(&snapshot, &decision);

        // Pre-forward listener guard (P4 + P16). A TLS connection cannot be
        // misdirected and a cleartext request cannot be served by an
        // HTTPS-only site; both are answered before any forwarding.
        if let Some(facts) = &facts {
            let same_site_as_sni = sni
                .as_ref()
                .map(|sni| {
                    snapshot
                        .certs
                        .lookup(sni)
                        .map(|cert| cert.site() == facts.name)
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if let Some(status) = preforward_status(sni.is_some(), same_site_as_sni, facts) {
                tracing::debug!(
                    host = %host,
                    site = %facts.name,
                    status,
                    "request refused by the listener guard before forwarding"
                );
                session.respond_error(status).await?;
                return Ok(true);
            }
        }

        match decision {
            RouteDecision::Forward { site, site_idx } => {
                ctx.route = Some(RouteTarget::Forward(site_idx));
                ctx.site = Some(site);
                ctx.snapshot = Some(snapshot);
                Ok(false)
            }
            RouteDecision::NotFound => {
                session.respond_error(404).await?;
                Ok(true)
            }
            // OpenStack lane (P7): firewall ACL → discovery → upstream.
            RouteDecision::OpenStack {
                site_idx,
                instance,
                port,
            } => {
                match openstack_gate(&snapshot, site_idx, &instance, port, client_ip(session)).await
                {
                    OpenStackOutcome::Deny(code) => {
                        session.respond_error(code).await?;
                        Ok(true)
                    }
                    OpenStackOutcome::Serve {
                        site,
                        port,
                        resolved,
                    } => {
                        ctx.route = Some(RouteTarget::OpenStack {
                            site_idx,
                            instance: instance.clone(),
                            port,
                        });
                        ctx.site = Some(site);
                        ctx.instance = Some(instance);
                        ctx.openstack_port = Some(port);
                        ctx.resolved = Some(resolved);
                        ctx.upstream_path = upstream_path;
                        ctx.snapshot = Some(snapshot);
                        Ok(false)
                    }
                }
            }
        }
    }

    async fn upstream_peer(&self, session: &mut Session, ctx: &mut Ctx) -> Result<Box<HttpPeer>> {
        // The snapshot taken in `request_filter` (FIX #3); every filter reads
        // the same value.
        let snapshot = ctx.snapshot.as_deref().ok_or_else(|| {
            Error::explain(
                ErrorType::HTTPStatus(502),
                "request context has no configuration snapshot",
            )
        })?;

        // OpenStack peers recompute per attempt so the fixed-address fallback
        // (`ctx.use_fixed`, set by `fail_to_connect`) takes effect on retry.
        let addr = match ctx.route.clone() {
            Some(RouteTarget::OpenStack { .. }) => {
                let resolved = ctx.resolved.as_ref().ok_or_else(|| {
                    Error::explain(
                        ErrorType::HTTPStatus(502),
                        "openstack route without a resolved instance",
                    )
                })?;
                let port = ctx.openstack_port.ok_or_else(|| {
                    Error::explain(
                        ErrorType::HTTPStatus(502),
                        "openstack route without a target port",
                    )
                })?;
                pick_upstream(resolved, port, ctx.use_fixed).ok_or_else(|| {
                    Error::explain(
                        ErrorType::HTTPStatus(502),
                        "no usable openstack upstream address",
                    )
                })?
            }
            _ => {
                let site = ctx.site.as_deref().ok_or_else(|| {
                    Error::explain(
                        ErrorType::HTTPStatus(502),
                        "no forward site resolved for request",
                    )
                })?;

                // An instance pick is pinned for a retry (so the fallback
                // retries the same instance); everything else re-selects here
                // so each attempt re-runs load balancing. A fresh selection
                // fetches the instance's cached resolution from the same lock
                // scope (OPT-3).
                let picked = match reuse_pick(&ctx.pool_pick, ctx.retries) {
                    Some(pinned) => ResolvedPick {
                        pick: pinned,
                        cached: None,
                    },
                    None => {
                        let selected =
                            select_pick(snapshot, site, client_ip(session)).ok_or_else(|| {
                                Error::explain(
                                    ErrorType::HTTPStatus(502),
                                    format!("no healthy upstream for forward site '{site}'"),
                                )
                            })?;
                        ctx.pool_pick = Some(selected.pick.clone());
                        selected
                    }
                };

                match picked.pick {
                    PoolPick::Static(addr) => {
                        ctx.resolved = None;
                        addr
                    }
                    PoolPick::Instance { instance, port } => {
                        // Record the resolution on the Ctx so `fail_to_connect`
                        // can fall back to this same pick's fixed address. The
                        // pool's cached resolution (from `select_pick`) avoids a
                        // second lock; a miss resolves on the fly.
                        let resolved = match picked.cached {
                            Some(cached) => cached,
                            None => resolve_instance_pick(snapshot, site, &instance)
                                .await
                                .ok_or_else(|| {
                                    Error::explain(
                                        ErrorType::HTTPStatus(502),
                                        format!(
                                            "forward instance '{instance}' on site '{site}' could not be resolved"
                                        ),
                                    )
                                })?,
                        };
                        ctx.resolved = Some(resolved);
                        pick_upstream(&resolved, port, ctx.use_fixed).ok_or_else(|| {
                            Error::explain(
                                ErrorType::HTTPStatus(502),
                                format!(
                                    "no usable address for forward instance '{instance}' on site '{site}'"
                                ),
                            )
                        })?
                    }
                }
            }
        };
        ctx.upstream = Some(addr);

        let mut peer = HttpPeer::new(addr, false, String::new());
        peer.options.connection_timeout = Some(Duration::from_secs(UPSTREAM_CONNECT_TIMEOUT_SECS));
        peer.options.read_timeout = Some(Duration::from_secs(UPSTREAM_READ_TIMEOUT_SECS));
        Ok(Box::new(peer))
    }

    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Ctx,
    ) -> Result<()> {
        // Path-addressed OpenStack sites strip the `/{instance}_{port}` prefix;
        // every other route keeps the downstream request path unchanged.
        if let Some(path) = ctx.upstream_path.as_deref() {
            let target = rewrite_upstream_target(upstream_request, path);
            upstream_request
                .set_raw_path(target.as_bytes())
                .map_err(|_| {
                    Error::explain(
                        ErrorType::InternalError,
                        "path-addressed route produced an invalid upstream target",
                    )
                })?;
        }
        Ok(())
    }

    fn fail_to_connect(
        &self,
        _session: &mut Session,
        peer: &HttpPeer,
        ctx: &mut Ctx,
        mut e: Box<Error>,
    ) -> Box<Error> {
        ctx.retries = ctx.retries.saturating_add(1);
        let retry = match &ctx.route {
            // OpenStack: retry once, switching to the fixed address when the
            // floating address is unreachable (`discovery.md` §5).
            Some(RouteTarget::OpenStack { .. }) => {
                let fallback = ctx
                    .resolved
                    .as_ref()
                    .map(|resolved| should_fallback_to_fixed(resolved, ctx.retries))
                    .unwrap_or(false);
                if fallback {
                    ctx.use_fixed = true;
                }
                fallback
            }
            _ => match ctx.pool_pick.as_ref() {
                // Instance pick: retry once against the SAME instance's fixed
                // address (never re-select a different instance); if it has no
                // distinct fixed address, fail the request rather than retry.
                Some(PoolPick::Instance { .. }) => {
                    if instance_fallback(ctx.pool_pick.as_ref(), ctx.resolved.as_ref(), ctx.retries)
                    {
                        ctx.use_fixed = true;
                        true
                    } else {
                        false
                    }
                }
                _ => should_retry_connect(ctx.retries, MAX_CONNECT_RETRIES),
            },
        };
        e.set_retry(retry);
        tracing::warn!(
            upstream = ?peer._address,
            attempt = ctx.retries,
            retry,
            "upstream connect failure"
        );
        e
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut Ctx,
    ) -> Result<()> {
        set_header(upstream_response, "Server", SERVER_HEADER);
        set_header(upstream_response, "X-Content-Type-Options", "nosniff");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::{
        Addressing, Backend, BackendTarget, Config, ForwardSite, LbMode, OpenStackSite,
    };

    fn forward_site(name: &str, domain: &str, ports: &[(u16, u32)]) -> ForwardSite {
        ForwardSite {
            name: name.to_owned(),
            domain: domain.to_owned(),
            http: true,
            https: false,
            cert_file: None,
            key_file: None,
            openstack_env: None,
            backends: ports
                .iter()
                .map(|(port, weight)| Backend {
                    target: BackendTarget::Addr(SocketAddr::from(([127, 0, 0, 1], *port))),
                    weight: *weight,
                })
                .collect(),
            lb_mode: LbMode::RoundRobin,
            health_check: None,
        }
    }

    /// A committed firewall directory whose `web.role` allows port 80, used as
    /// the default `firewall_dir` for proxy-test openstack sites (P16).
    const FW_DIR: &str = "tests/fixtures/openstack-firewall";

    fn openstack_site(name: &str, base_domain: &str) -> OpenStackSite {
        OpenStackSite {
            name: name.to_owned(),
            base_domain: base_domain.to_owned(),
            addressing: Addressing::Subdomain,
            http: true,
            https: false,
            cert_file: None,
            key_file: None,
            firewall_dir: std::path::PathBuf::from(FW_DIR),
            openstack_env: "prod".to_owned(),
        }
    }

    fn state(forward: Vec<ForwardSite>, openstack: Vec<OpenStackSite>) -> SharedState {
        let config = Config {
            forward,
            openstack,
            openstack_envs: std::collections::HashMap::new(),
        };
        SharedState::try_new(config).expect("shared state builds")
    }

    fn path_openstack_site(name: &str, base_domain: &str) -> OpenStackSite {
        let mut site = openstack_site(name, base_domain);
        site.addressing = Addressing::Path;
        site
    }

    // ----- decide_route (host normalisation -> route / 404) -----

    #[test]
    fn decide_route_matches_forward_site_case_insensitively() {
        let state = state(
            vec![forward_site("www", "www.example.com", &[(18081, 1)])],
            vec![],
        );
        assert_eq!(
            decide_route(&state.snapshot(), "WWW.Example.COM:80"),
            RouteDecision::Forward {
                site: "www".to_owned(),
                site_idx: 0,
            }
        );
    }

    #[test]
    fn decide_route_returns_not_found_for_unknown_host() {
        let state = state(
            vec![forward_site("www", "www.example.com", &[(18081, 1)])],
            vec![],
        );
        assert_eq!(
            decide_route(&state.snapshot(), "unknown.test"),
            RouteDecision::NotFound
        );
        assert_eq!(decide_route(&state.snapshot(), ""), RouteDecision::NotFound);
    }

    #[test]
    fn decide_route_matches_openstack_wildcard() {
        let state = state(vec![], vec![openstack_site("rent", "rent.do.top")]);
        assert_eq!(
            decide_route(&state.snapshot(), "my-app-8080.rent.do.top"),
            RouteDecision::OpenStack {
                site_idx: 0,
                instance: "my-app".to_owned(),
                port: 8080,
            }
        );
        // Bare base domain is not routable.
        assert_eq!(
            decide_route(&state.snapshot(), "rent.do.top"),
            RouteDecision::NotFound
        );
    }

    #[test]
    fn decide_request_routes_path_addressed_site_and_strips_prefix() {
        let state = state(vec![], vec![path_openstack_site("rent", "rent.do.top")]);
        let (decision, upstream_path) =
            decide_request(&state.snapshot(), "RENT.DO.TOP:80", "/my-app_8080/api/v1");
        assert_eq!(
            decision,
            RouteDecision::OpenStack {
                site_idx: 0,
                instance: "my-app".to_owned(),
                port: 8080,
            }
        );
        assert_eq!(upstream_path.as_deref(), Some("/api/v1"));
    }

    #[test]
    fn decide_request_does_not_route_path_site_by_wildcard_host() {
        let state = state(vec![], vec![path_openstack_site("rent", "rent.do.top")]);
        assert_eq!(
            decide_request(&state.snapshot(), "my-app-8080.rent.do.top", "/api/v1"),
            (RouteDecision::NotFound, None)
        );
    }

    #[test]
    fn decide_request_keeps_original_path_for_forward_site() {
        let state = state(
            vec![forward_site("www", "www.example.com", &[(18081, 1)])],
            vec![],
        );
        let (decision, upstream_path) =
            decide_request(&state.snapshot(), "www.example.com", "/my-app_8080/api");
        assert_eq!(
            decision,
            RouteDecision::Forward {
                site: "www".to_owned(),
                site_idx: 0,
            }
        );
        assert_eq!(upstream_path, None);
    }

    #[test]
    fn rewrite_upstream_target_preserves_query_string() {
        let request = RequestHeader::build("GET", b"/my-app_8080/api?x=1&y=two", None)
            .expect("request builds");
        assert_eq!(rewrite_upstream_target(&request, "/api"), "/api?x=1&y=two");
    }

    #[test]
    fn rewrite_upstream_target_drops_query_when_original_has_none() {
        let request = RequestHeader::build("GET", b"/my-app_8080/", None).expect("request builds");
        assert_eq!(rewrite_upstream_target(&request, "/"), "/");
    }

    // ----- select_backend -----

    #[test]
    fn select_backend_returns_a_static_pool_pick() {
        let state = state(
            vec![forward_site(
                "www",
                "www.example.com",
                &[(18081, 1), (18082, 1)],
            )],
            vec![],
        );
        let selected = select_backend(&state.snapshot(), "www", Some(IpAddr::from([10, 0, 0, 1])));
        assert!(
            selected == Some(PoolPick::Static(SocketAddr::from(([127, 0, 0, 1], 18081))))
                || selected == Some(PoolPick::Static(SocketAddr::from(([127, 0, 0, 1], 18082))))
        );
    }

    #[test]
    fn select_backend_returns_an_instance_pick() {
        let mut site = forward_site("apps", "apps.example.com", &[]);
        site.openstack_env = Some("prod".to_owned());
        site.backends = vec![Backend {
            target: BackendTarget::Instance {
                instance: "INS001".to_owned(),
                port: 8080,
            },
            weight: 1,
        }];
        let state = state(vec![site], vec![]);
        assert_eq!(
            select_backend(&state.snapshot(), "apps", None),
            Some(PoolPick::Instance {
                instance: "INS001".to_owned(),
                port: 8080,
            })
        );
    }

    #[test]
    fn select_backend_unknown_site_returns_none() {
        let state = state(
            vec![forward_site("www", "www.example.com", &[(18081, 1)])],
            vec![],
        );
        assert_eq!(select_backend(&state.snapshot(), "missing", None), None);
    }

    // ----- retry policy -----

    #[test]
    fn should_retry_connect_allows_exactly_one_retry() {
        // failures counted after the increment.
        assert!(should_retry_connect(1, 1), "first failure retries once");
        assert!(!should_retry_connect(2, 1), "second failure gives up");
    }

    #[test]
    fn should_retry_connect_with_zero_max_never_retries() {
        assert!(!should_retry_connect(1, 0));
    }

    // ----- 421 misdirected-request decision -----

    #[test]
    fn should_421_rejects_http_only_site_over_tls() {
        // A site that does not serve HTTPS is unreachable on the TLS listener.
        assert!(should_421(false, true));
        assert!(should_421(false, false));
    }

    #[test]
    fn should_421_rejects_https_site_when_cert_belongs_elsewhere() {
        assert!(should_421(true, false));
    }

    #[test]
    fn should_421_allows_matching_https_site() {
        assert!(!should_421(true, true));
    }

    // ----- P16: plain-HTTP listener guard -----

    #[test]
    fn should_serve_http_is_table_driven() {
        // http:false + cleartext -> deny; http:true + cleartext -> allow;
        // a TLS request is never gated here (the 421 guard owns 443).
        assert!(
            !should_serve_http(false, false),
            "http:false cleartext denied"
        );
        assert!(
            should_serve_http(true, false),
            "http:true cleartext allowed"
        );
        assert!(
            should_serve_http(false, true),
            "TLS passes to the 421 guard"
        );
        assert!(should_serve_http(true, true), "TLS passes to the 421 guard");
    }

    #[test]
    fn request_filter_guard_denies_cleartext_http_false_site() {
        // request_filter intent: after routing, a site with `http: false` is
        // answered 404 on the plain-HTTP listener (mirror of the 421 guard),
        // while the same site is served over TLS when its cert was selected.
        let mut site = forward_site("secure", "secure.example.com", &[(18081, 1)]);
        site.http = false;
        site.https = true;
        site.cert_file = Some("tests/fixtures/certs/www.example.com.crt".into());
        site.key_file = Some("tests/fixtures/certs/www.example.com.key".into());
        let shared = state(vec![site], vec![]);
        let snapshot = shared.snapshot();

        let decision = decide_route(&snapshot, "secure.example.com:80");
        let facts = site_facts(&snapshot, &decision).expect("the site matches");
        assert_eq!(
            preforward_status(false, false, &facts),
            Some(404),
            "cleartext request to an http:false site must be refused"
        );
        assert_eq!(
            preforward_status(true, true, &facts),
            None,
            "the same site is served over TLS"
        );
    }

    #[test]
    fn request_filter_guard_answers_421_for_https_false_site_over_tls() {
        let facts = SiteFacts {
            http: true,
            https: false,
            name: "plain",
        };
        assert_eq!(preforward_status(true, false, &facts), Some(421));
        // The same http:true site is fine on the cleartext listener.
        assert_eq!(preforward_status(false, false, &facts), None);
    }

    // ----- P7: firewall -> status mapping -----

    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::firewall::build_firewall;

    fn ip(octets: [u8; 4]) -> IpAddr {
        IpAddr::from(octets)
    }

    fn firewall_with(instance: &str, body: &str) -> FirewallTable {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(format!("{instance}.role")), body).expect("write role");
        build_firewall(dir.path()).expect("firewall builds")
    }

    #[test]
    fn firewall_verdict_skips_site_without_firewall() {
        assert_eq!(
            firewall_verdict_to_http(None, "web", 80, ip([127, 0, 0, 1]), false),
            None
        );
    }

    #[test]
    fn firewall_verdict_allows_open_port() {
        let table = firewall_with("web", "allowed_ports: [80]\n");
        assert_eq!(
            firewall_verdict_to_http(Some(&table), "web", 80, ip([127, 0, 0, 1]), true),
            None
        );
    }

    #[test]
    fn firewall_verdict_denies_unopened_port() {
        let table = firewall_with("web", "allowed_ports: [80]\n");
        assert_eq!(
            firewall_verdict_to_http(Some(&table), "web", 8080, ip([127, 0, 0, 1]), true),
            Some(403)
        );
    }

    #[test]
    fn firewall_verdict_denies_instance_without_role() {
        let table = firewall_with("web", "allowed_ports: [80]\n");
        assert_eq!(
            firewall_verdict_to_http(Some(&table), "ghost", 80, ip([127, 0, 0, 1]), true),
            Some(403)
        );
    }

    #[test]
    fn firewall_verdict_denies_whitelisted_out_client() {
        let table = firewall_with("web", "allowed_ports: [80]\nwhitelist: [10.0.0.0/8]\n");
        assert_eq!(
            firewall_verdict_to_http(Some(&table), "web", 80, ip([127, 0, 0, 1]), true),
            Some(403)
        );
    }

    #[test]
    fn firewall_verdict_denies_blacklisted_client() {
        let table = firewall_with("web", "allowed_ports: [80]\nblacklist: [127.0.0.0/8]\n");
        assert_eq!(
            firewall_verdict_to_http(Some(&table), "web", 80, ip([127, 0, 0, 1]), true),
            Some(403)
        );
    }

    #[test]
    fn firewall_verdict_fails_closed_when_site_has_firewall_but_no_table() {
        assert_eq!(
            firewall_verdict_to_http(None, "web", 80, ip([127, 0, 0, 1]), true),
            Some(403)
        );
    }

    // ----- P8: firewall denial metric label -----

    #[test]
    fn firewall_denial_reason_labels_match_the_verdict() {
        let table = firewall_with("web", "allowed_ports: [80]\n");
        // Allowed and no-firewall cases produce no metric.
        assert_eq!(
            firewall_denial_reason(Some(&table), "web", 80, ip([127, 0, 0, 1]), true),
            None
        );
        assert_eq!(
            firewall_denial_reason(None, "web", 80, ip([127, 0, 0, 1]), false),
            None
        );
        // Each denial reason maps to a distinct label.
        assert_eq!(
            firewall_denial_reason(Some(&table), "ghost", 80, ip([127, 0, 0, 1]), true),
            Some("no_role")
        );
        assert_eq!(
            firewall_denial_reason(Some(&table), "web", 8080, ip([127, 0, 0, 1]), true),
            Some("port_not_allowed")
        );
        let banned = firewall_with("web", "allowed_ports: [80]\nblacklist: [127.0.0.0/8]\n");
        assert_eq!(
            firewall_denial_reason(Some(&banned), "web", 80, ip([127, 0, 0, 1]), true),
            Some("blacklisted")
        );
        let locked = firewall_with("web", "allowed_ports: [80]\nwhitelist: [10.0.0.0/8]\n");
        assert_eq!(
            firewall_denial_reason(Some(&locked), "web", 80, ip([127, 0, 0, 1]), true),
            Some("not_whitelisted")
        );
        assert_eq!(
            firewall_denial_reason(None, "web", 80, ip([127, 0, 0, 1]), true),
            Some("no_table")
        );
    }

    // ----- P7: resolve error -> status mapping -----

    #[test]
    fn resolve_error_status_mapping() {
        assert_eq!(resolve_error_to_status(&ResolveError::NotFound), 404);
        assert_eq!(resolve_error_to_status(&ResolveError::AuthFailed), 502);
        assert_eq!(
            resolve_error_to_status(&ResolveError::DiscoveryUnavailable("boom".to_owned())),
            502
        );
        assert_eq!(resolve_error_to_status(&ResolveError::NoAddress), 502);
    }

    // ----- P7: upstream address picking -----

    fn resolved(floating: Option<[u8; 4]>, fixed: Option<[u8; 4]>) -> ResolvedInstance {
        ResolvedInstance {
            floating: floating.map(ip),
            fixed: fixed.map(ip),
        }
    }

    #[test]
    fn pick_upstream_prefers_floating_then_fixed() {
        let inst = resolved(Some([203, 0, 113, 10]), Some([192, 168, 1, 10]));
        assert_eq!(
            pick_upstream(&inst, 80, false),
            Some(SocketAddr::from(([203, 0, 113, 10], 80)))
        );
        assert_eq!(
            pick_upstream(&inst, 80, true),
            Some(SocketAddr::from(([192, 168, 1, 10], 80)))
        );
    }

    #[test]
    fn pick_upstream_falls_back_to_fixed_when_floating_absent() {
        let inst = resolved(None, Some([192, 168, 1, 20]));
        assert_eq!(
            pick_upstream(&inst, 8080, false),
            Some(SocketAddr::from(([192, 168, 1, 20], 8080)))
        );
    }

    #[test]
    fn pick_upstream_none_when_requested_address_absent() {
        let floating_only = resolved(Some([203, 0, 113, 11]), None);
        assert_eq!(pick_upstream(&floating_only, 80, true), None);
    }

    // ----- P7: floating -> fixed fallback decision -----

    #[test]
    fn fallback_allowed_once_when_fixed_differs() {
        let inst = resolved(Some([203, 0, 113, 10]), Some([192, 168, 1, 10]));
        assert!(should_fallback_to_fixed(&inst, 1));
        assert!(!should_fallback_to_fixed(&inst, 2), "one retry only");
    }

    #[test]
    fn fallback_disabled_without_distinct_fixed() {
        let fixed_only = resolved(None, Some([192, 168, 1, 20]));
        assert!(!should_fallback_to_fixed(&fixed_only, 1));
        let floating_only = resolved(Some([203, 0, 113, 11]), None);
        assert!(!should_fallback_to_fixed(&floating_only, 1));
        let same = resolved(Some([10, 0, 0, 1]), Some([10, 0, 0, 1]));
        assert!(!should_fallback_to_fixed(&same, 1));
    }

    // ----- C3: forward instance pick / retry decisions -----

    #[test]
    fn instance_fallback_retries_the_same_pick_once() {
        let pick = PoolPick::Instance {
            instance: "INS001".to_owned(),
            port: 8080,
        };
        let distinct = resolved(Some([203, 0, 113, 10]), Some([192, 168, 1, 10]));
        assert!(instance_fallback(Some(&pick), Some(&distinct), 1));
        assert!(
            !instance_fallback(Some(&pick), Some(&distinct), 2),
            "one retry only"
        );
        // No distinct fixed address -> no retry.
        assert!(!instance_fallback(
            Some(&pick),
            Some(&resolved(Some([203, 0, 113, 11]), None)),
            1
        ));
        // A static pick never uses the instance fallback path.
        let static_pick = PoolPick::Static(SocketAddr::from(([127, 0, 0, 1], 80)));
        assert!(!instance_fallback(Some(&static_pick), Some(&distinct), 1));
    }

    #[test]
    fn reuse_pick_pins_instances_and_reselects_static() {
        let instance = PoolPick::Instance {
            instance: "INS001".to_owned(),
            port: 8080,
        };
        assert_eq!(
            reuse_pick(&Some(instance.clone()), 1),
            Some(instance.clone())
        );
        assert_eq!(
            reuse_pick(&Some(instance), 0),
            None,
            "first attempt selects fresh"
        );
        let static_pick = PoolPick::Static(SocketAddr::from(([127, 0, 0, 1], 80)));
        assert_eq!(
            reuse_pick(&Some(static_pick), 1),
            None,
            "static picks re-select on retry"
        );
        assert_eq!(reuse_pick(&None, 1), None);
    }

    fn instance_site(name: &str, domain: &str) -> ForwardSite {
        ForwardSite {
            name: name.to_owned(),
            domain: domain.to_owned(),
            http: true,
            https: false,
            cert_file: None,
            key_file: None,
            openstack_env: Some("prod".to_owned()),
            backends: vec![Backend {
                target: BackendTarget::Instance {
                    instance: "INS001".to_owned(),
                    port: 8080,
                },
                weight: 1,
            }],
            lb_mode: LbMode::RoundRobin,
            health_check: None,
        }
    }

    /// A state with an instance site whose env resolver is injected under the
    /// environment key (`prod`).
    fn instance_state(resolver: Arc<dyn crate::openstack::Resolver>) -> SharedState {
        let shared = state(vec![instance_site("apps", "apps.example.com")], vec![]);
        let mut snapshot = shared.snapshot().shallow();
        let mut map = (*snapshot.resolvers).clone();
        map.insert("prod".to_owned(), resolver);
        snapshot.resolvers = Arc::new(map);
        shared.store(snapshot);
        shared
    }

    #[tokio::test]
    async fn forward_instance_pick_resolves_on_the_fly_with_fixed_fallback() {
        let shared = instance_state(Arc::new(FakeResolver::ok(resolved(
            Some([203, 0, 113, 10]),
            Some([192, 168, 1, 10]),
        ))));
        let snapshot = shared.snapshot();
        assert_eq!(
            pick_instance_upstream(&snapshot, "apps", "INS001", 8080, false).await,
            Some(SocketAddr::from(([203, 0, 113, 10], 8080)))
        );
        // The retry attempt uses the fixed address of the SAME pick.
        assert_eq!(
            pick_instance_upstream(&snapshot, "apps", "INS001", 8080, true).await,
            Some(SocketAddr::from(([192, 168, 1, 10], 8080)))
        );
    }

    #[tokio::test]
    async fn forward_instance_pick_prefers_the_pool_cached_resolution() {
        // The resolver always errors; a seeded cache still serves the address.
        let shared = instance_state(Arc::new(FakeResolver::err(
            ResolveError::DiscoveryUnavailable("down".to_owned()),
        )));
        let snapshot = shared.snapshot();
        match snapshot.lbs.get("apps").expect("pool").as_ref() {
            crate::lb::ForwardBackends::Instance(pool) => {
                pool.seed_resolution("INS001", resolved(Some([203, 0, 113, 10]), None));
            }
            crate::lb::ForwardBackends::Static(_) => panic!("expected an instance pool"),
        }
        assert_eq!(
            pick_instance_upstream(&snapshot, "apps", "INS001", 8080, false).await,
            Some(SocketAddr::from(([203, 0, 113, 10], 8080)))
        );
    }

    /// OPT-3: the steady-state selection returns the pool's cached resolution
    /// in the same lock scope, so the proxy needs no second lock.
    #[test]
    fn select_pick_fetches_cached_resolution_in_one_call() {
        let shared = instance_state(Arc::new(FakeResolver::err(
            ResolveError::DiscoveryUnavailable("down".to_owned()),
        )));
        let snapshot = shared.snapshot();
        let cached = resolved(Some([203, 0, 113, 10]), None);
        match snapshot.lbs.get("apps").expect("pool").as_ref() {
            crate::lb::ForwardBackends::Instance(pool) => pool.seed_resolution("INS001", cached),
            crate::lb::ForwardBackends::Static(_) => panic!("expected an instance pool"),
        }
        let selected = select_pick(&snapshot, "apps", None).expect("a pick");
        assert_eq!(
            selected.pick,
            PoolPick::Instance {
                instance: "INS001".to_owned(),
                port: 8080,
            }
        );
        assert_eq!(selected.cached, Some(cached));
    }

    #[tokio::test]
    async fn forward_instance_resolution_failures_all_map_to_none() {
        // Every resolve error becomes a request-time 502 (i.e. `None` here).
        for err in [
            ResolveError::NotFound,
            ResolveError::NoAddress,
            ResolveError::AuthFailed,
            ResolveError::DiscoveryUnavailable("down".to_owned()),
        ] {
            let shared = instance_state(Arc::new(FakeResolver::err(err)));
            assert_eq!(
                pick_instance_upstream(&shared.snapshot(), "apps", "INS001", 8080, false).await,
                None
            );
        }
    }

    #[tokio::test]
    async fn forward_instance_pick_without_resolver_is_none() {
        // An instance site with no env resolver cannot resolve -> 502.
        let shared = state(vec![instance_site("apps", "apps.example.com")], vec![]);
        assert_eq!(
            pick_instance_upstream(&shared.snapshot(), "apps", "INS001", 8080, false).await,
            None
        );
    }

    // ----- P7: openstack_gate orchestration (fake Resolver injected) -----

    /// A fake resolver: the sanctioned external-boundary stub for the trait
    /// injected through `SharedState::resolvers`.
    struct FakeResolver {
        reply: Result<ResolvedInstance, ResolveError>,
        calls: AtomicUsize,
    }

    impl FakeResolver {
        fn ok(resolved: ResolvedInstance) -> Self {
            Self {
                reply: Ok(resolved),
                calls: AtomicUsize::new(0),
            }
        }

        fn err(err: ResolveError) -> Self {
            Self {
                reply: Err(err),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl crate::openstack::Resolver for FakeResolver {
        async fn resolve(&self, _instance: &str) -> Result<ResolvedInstance, ResolveError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.reply.clone()
        }
    }

    fn openstack_site_with_firewall(
        name: &str,
        base_domain: &str,
        dir: &std::path::Path,
    ) -> OpenStackSite {
        let mut site = openstack_site(name, base_domain);
        site.firewall_dir = dir.to_path_buf();
        site
    }

    fn inject_resolver(
        shared: &SharedState,
        site: &str,
        resolver: Arc<dyn crate::openstack::Resolver>,
    ) {
        let mut snapshot = shared.snapshot().shallow();
        let mut map = (*snapshot.resolvers).clone();
        map.insert(site.to_owned(), resolver);
        snapshot.resolvers = Arc::new(map);
        shared.store(snapshot);
    }

    /// Replace the current snapshot's resolver map with an empty one (test seam).
    fn clear_resolvers(shared: &SharedState) {
        let mut snapshot = shared.snapshot().shallow();
        snapshot.resolvers = Arc::new(std::collections::HashMap::new());
        shared.store(snapshot);
    }

    #[tokio::test]
    async fn gate_serves_after_acl_allow_and_resolve() {
        let shared = state(vec![], vec![openstack_site("rent", "rent.do.top")]);
        let fake = Arc::new(FakeResolver::ok(resolved(
            Some([203, 0, 113, 10]),
            Some([192, 168, 1, 10]),
        )));
        inject_resolver(&shared, "prod", fake.clone());

        let outcome =
            openstack_gate(&shared.snapshot(), 0, "web", 80, Some(ip([127, 0, 0, 1]))).await;
        assert_eq!(
            outcome,
            OpenStackOutcome::Serve {
                site: "rent".to_owned(),
                port: 80,
                resolved: resolved(Some([203, 0, 113, 10]), Some([192, 168, 1, 10])),
            }
        );
        assert_eq!(fake.calls(), 1);
    }

    #[tokio::test]
    async fn gate_denies_403_on_acl_and_skips_discovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("web.role"), "allowed_ports: [80]\n").expect("write role");
        let shared = state(
            vec![],
            vec![openstack_site_with_firewall(
                "rent",
                "rent.do.top",
                dir.path(),
            )],
        );
        let fake = Arc::new(FakeResolver::ok(resolved(Some([203, 0, 113, 10]), None)));
        inject_resolver(&shared, "prod", fake.clone());

        // Port 8080 is not open for `web`.
        let outcome =
            openstack_gate(&shared.snapshot(), 0, "web", 8080, Some(ip([127, 0, 0, 1]))).await;
        assert_eq!(outcome, OpenStackOutcome::Deny(403));
        assert_eq!(fake.calls(), 0, "ACL denial must not reach discovery");
    }

    #[tokio::test]
    async fn gate_denies_403_for_instance_without_role() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("web.role"), "allowed_ports: [80]\n").expect("write role");
        let shared = state(
            vec![],
            vec![openstack_site_with_firewall(
                "rent",
                "rent.do.top",
                dir.path(),
            )],
        );
        inject_resolver(
            &shared,
            "prod",
            Arc::new(FakeResolver::ok(resolved(Some([10, 0, 0, 1]), None))),
        );

        let outcome =
            openstack_gate(&shared.snapshot(), 0, "ghost", 80, Some(ip([127, 0, 0, 1]))).await;
        assert_eq!(outcome, OpenStackOutcome::Deny(403));
    }

    #[tokio::test]
    async fn gate_denies_403_for_whitelisted_out_client() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("web.role"),
            "allowed_ports: [80]\nwhitelist: [10.0.0.0/8]\n",
        )
        .expect("write role");
        let shared = state(
            vec![],
            vec![openstack_site_with_firewall(
                "rent",
                "rent.do.top",
                dir.path(),
            )],
        );
        inject_resolver(
            &shared,
            "prod",
            Arc::new(FakeResolver::ok(resolved(Some([10, 0, 0, 1]), None))),
        );

        let outcome =
            openstack_gate(&shared.snapshot(), 0, "web", 80, Some(ip([127, 0, 0, 1]))).await;
        assert_eq!(outcome, OpenStackOutcome::Deny(403));
    }

    #[tokio::test]
    async fn gate_maps_resolve_errors_to_status() {
        let shared = state(vec![], vec![openstack_site("rent", "rent.do.top")]);
        for (err, want) in [
            (ResolveError::NotFound, 404),
            (ResolveError::AuthFailed, 502),
            (ResolveError::DiscoveryUnavailable("down".to_owned()), 502),
            (ResolveError::NoAddress, 502),
        ] {
            inject_resolver(&shared, "prod", Arc::new(FakeResolver::err(err)));
            let outcome =
                openstack_gate(&shared.snapshot(), 0, "web", 80, Some(ip([127, 0, 0, 1]))).await;
            assert_eq!(outcome, OpenStackOutcome::Deny(want));
        }
    }

    #[tokio::test]
    async fn gate_denies_404_when_site_index_is_missing() {
        let shared = state(vec![], vec![]);
        let outcome =
            openstack_gate(&shared.snapshot(), 3, "web", 80, Some(ip([127, 0, 0, 1]))).await;
        assert_eq!(outcome, OpenStackOutcome::Deny(404));
    }

    #[tokio::test]
    async fn gate_denies_502_when_no_resolver_configured() {
        let shared = state(vec![], vec![openstack_site("rent", "rent.do.top")]);
        // Drop the auto-built resolver for this site.
        clear_resolvers(&shared);
        let outcome =
            openstack_gate(&shared.snapshot(), 0, "web", 80, Some(ip([127, 0, 0, 1]))).await;
        assert_eq!(outcome, OpenStackOutcome::Deny(502));
    }
}
