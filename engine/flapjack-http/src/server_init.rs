//! Stub summary for engine/flapjack-http/src/server_init.rs.
use crate::analytics_cluster;
use crate::auth::KeyStore;
use crate::conversation_store::ConversationStore;
use crate::handlers::internal::{AddPeerRequest, ClusterStatusResponse};
use crate::handlers::AppState;
use crate::middleware::{TrustedProxyMatcher, DEFAULT_TRUSTED_PROXY_CIDRS};
use crate::notifications::{init_global_notifier, NotificationService};
use crate::pause_registry;
use crate::ssl_startup::{initialize_ssl_material_for_mode, ConfiguredSslMaterial};
use crate::startup::{ServerConfig, StartupPersistenceMode};
use crate::tls_serve::ReloadableTlsResolver;
use crate::usage_persistence::UsagePersistence;
use flapjack::analytics::{AnalyticsCollector, AnalyticsConfig, AnalyticsQueryEngine};
use flapjack::dictionaries::manager::DictionaryManager;
use flapjack::experiments::store::ExperimentStore;
use flapjack::recommend::RecommendConfig;
use flapjack::IndexManager;
use flapjack_replication::config::{NodeConfig, PeerConfig};
use flapjack_replication::manager::ReplicationManager;
use flapjack_replication::peer::REPLICATION_PEER_APPLICATION_ID;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::handlers::metrics::MetricsState;
use crate::usage_middleware::TenantUsageCounters;
use dashmap::DashMap;

/// TODO: Document InfrastructureState.
pub(crate) struct InfrastructureState {
    pub global_mutation_fence: pause_registry::GlobalMutationFence,
    pub startup_persistence_mode: StartupPersistenceMode,
    pub manager: Arc<IndexManager>,
    pub dictionary_manager: Arc<DictionaryManager>,
    pub node_config: NodeConfig,
    pub bind_addr: String,
    pub trusted_proxy_matcher: Arc<TrustedProxyMatcher>,
    pub replication_manager: Option<Arc<ReplicationManager>>,
    pub managed_ssl: Option<ConfiguredSslMaterial>,
    pub tls_resolver: Option<Arc<ReloadableTlsResolver>>,
    pub analytics_config: AnalyticsConfig,
    pub analytics_collector: Arc<AnalyticsCollector>,
    pub analytics_engine: Arc<AnalyticsQueryEngine>,
    pub metrics_state: Option<MetricsState>,
    pub usage_counters: Arc<DashMap<String, TenantUsageCounters>>,
    pub usage_persistence: Option<Arc<UsagePersistence>>,
    pub geoip_reader: Option<Arc<crate::geoip::GeoIpReader>>,
    pub notification_service: Option<Arc<NotificationService>>,
    pub s3_config: Option<flapjack::index::s3::S3Config>,
    pub s3_snapshot_interval_secs: Option<u64>,
    #[cfg(feature = "otel")]
    pub otel_guard: Option<crate::otel::OtelGuard>,
}

/// Lightweight startup dependency projection used for summary logging and unit tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartupSummary {
    pub s3_snapshots_enabled: bool,
    pub s3_snapshot_interval_secs: Option<u64>,
    pub replication_peer_count: usize,
    pub ssl_enabled: bool,
    pub analytics_enabled: bool,
    pub geoip_enabled: bool,
    pub vector_search_compiled: bool,
    pub auth_enabled: bool,
}

impl StartupSummary {
    pub(crate) fn from_infrastructure(infra: &InfrastructureState, auth_enabled: bool) -> Self {
        Self {
            s3_snapshots_enabled: infra.s3_config.is_some(),
            s3_snapshot_interval_secs: infra.s3_snapshot_interval_secs,
            replication_peer_count: infra.node_config.peers.len(),
            // Reports auto-renewal, which needs the ACME manager itself; a node
            // that only observes already-published material is not "SSL enabled".
            ssl_enabled: infra
                .managed_ssl
                .as_ref()
                .is_some_and(|configured| configured.manager.is_some()),
            analytics_enabled: infra.analytics_config.enabled,
            geoip_enabled: infra.geoip_reader.is_some(),
            vector_search_compiled: cfg!(feature = "vector-search"),
            auth_enabled,
        }
    }
}

pub(crate) fn log_startup_summary(summary: &StartupSummary) {
    tracing::info!(
        s3_snapshots_enabled = summary.s3_snapshots_enabled,
        s3_snapshot_interval_secs = ?summary.s3_snapshot_interval_secs,
        replication_peer_count = summary.replication_peer_count,
        ssl_enabled = summary.ssl_enabled,
        analytics_enabled = summary.analytics_enabled,
        geoip_enabled = summary.geoip_enabled,
        vector_search_compiled = summary.vector_search_compiled,
        auth_enabled = summary.auth_enabled,
        "[startup] Dependency status summary"
    );
}

/// TODO: Document initialize_infrastructure.
pub(crate) async fn initialize_infrastructure(
    server_config: &ServerConfig,
    data_dir: &Path,
    admin_key: Option<String>,
    mut node_config: NodeConfig,
    global_mutation_fence: pause_registry::GlobalMutationFence,
    persistence_mode: StartupPersistenceMode,
) -> Result<InfrastructureState, Box<dyn std::error::Error>> {
    if std::env::var("FLAPJACK_HA_S3_LOG").as_deref() == Ok("1")
        && (!node_config.peers.is_empty() || node_config.bootstrap_peer.is_some())
    {
        return Err(
            std::io::Error::other("HA refuses replication peers and bootstrap peers").into(),
        );
    }
    flapjack::index::format_gate::require_compatible(data_dir)?;
    flapjack::dictionaries::persistence::DictionaryStore::validate_data_layout(data_dir)?;
    flapjack::personalization::PersonalizationProfileStore::validate_data_layout(data_dir)
        .map_err(std::io::Error::other)?;
    let manager = IndexManager::new(data_dir);
    manager.set_deleted_index_hold(
        crate::startup::deleted_index_hold_from_value(
            std::env::var(crate::startup::DELETED_INDEX_HOLD_SECS_ENV)
                .ok()
                .as_deref(),
        )
        .map_err(std::io::Error::other)?,
    );
    let dictionary_manager = Arc::new(flapjack::dictionaries::manager::DictionaryManager::new(
        data_dir,
    ));
    manager.set_dictionary_manager(Arc::clone(&dictionary_manager));

    log_bind_address_resolution(&node_config, server_config, data_dir);
    let bind_addr = node_config.bind_addr.clone();

    let trusted_proxy_matcher = initialize_trusted_proxies()?;
    // Replication and analytics rollup fan-out share the one credential resolved
    // by server startup.
    let peer_credential = server_config.replication_api_key_env.clone();
    let replication_manager =
        initialize_replication(&node_config, peer_credential.clone(), data_dir);
    if node_config.bootstrap_peer.is_some() {
        let replication_manager = replication_manager
            .as_ref()
            .expect("bootstrap intent must initialize replication manager");
        match global_mutation_fence.admit_mutation().await {
            Ok(_mutation_permit) => {
                let client = build_bootstrap_http_client()?;
                bootstrap_join_with_client(
                    &client,
                    &mut node_config,
                    replication_manager,
                    admin_key.as_deref(),
                )
                .await
                .map_err(std::io::Error::other)?;
            }
            Err(_) => {
                tracing::info!(
                    "release mutation fence is active; skipping bootstrap registration and membership persistence"
                );
            }
        }
    }
    initialize_analytics_cluster(&node_config, peer_credential);
    let managed_ssl = initialize_ssl_material_for_mode(persistence_mode).await;
    let (s3_config, s3_snapshot_interval_secs) =
        initialize_s3(data_dir, &manager, &global_mutation_fence).await?;

    let (analytics_config, analytics_collector, analytics_engine) =
        initialize_analytics_subsystem(server_config.api_profile).map_err(std::io::Error::other)?;
    manager.set_analytics_config(analytics_config.clone());
    manager.set_analytics_collector(Arc::clone(&analytics_collector));
    let metrics_state = Some(crate::handlers::metrics::MetricsState::new());
    let usage_counters = Arc::new(dashmap::DashMap::new());
    let usage_persistence =
        initialize_usage_persistence(data_dir, &usage_counters, persistence_mode);
    let geoip_reader = initialize_geoip(data_dir);
    let notification_service = initialize_notification_service().await;

    Ok(InfrastructureState {
        global_mutation_fence,
        startup_persistence_mode: persistence_mode,
        manager,
        dictionary_manager,
        node_config,
        bind_addr,
        trusted_proxy_matcher,
        replication_manager,
        managed_ssl,
        tls_resolver: None,
        analytics_config,
        analytics_collector,
        analytics_engine,
        metrics_state,
        usage_counters,
        usage_persistence,
        geoip_reader,
        notification_service,
        s3_config,
        s3_snapshot_interval_secs,
        #[cfg(feature = "otel")]
        otel_guard: None,
    })
}

fn build_bootstrap_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        // Bootstrap requests carry the admin key. Never let an authenticated
        // request escape the validated bootstrap origin through a redirect.
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

/// Logs the resolved bind address, node identity, and data directory at startup.
fn log_bind_address_resolution(
    node_config: &NodeConfig,
    server_config: &ServerConfig,
    data_dir: &Path,
) {
    let node_json_path = data_dir.join("node.json");
    if !node_json_path.exists() {
        return;
    }
    if node_config.bind_addr != server_config.bind_addr {
        tracing::warn!(
            requested = %server_config.bind_addr,
            node_json_bind_addr = %node_config.bind_addr,
            node_json = %node_json_path.display(),
            "bind address loaded from node.json overrides FLAPJACK_BIND_ADDR"
        );
    } else {
        tracing::info!(
            node_json_bind_addr = %node_config.bind_addr,
            node_json = %node_json_path.display(),
            "bind address loaded from node.json"
        );
    }
}

/// Parses `FLAPJACK_TRUSTED_PROXY_CIDRS` into a `TrustedProxyMatcher` for
/// extracting real client IPs from forwarded headers behind reverse proxies.
fn initialize_trusted_proxies() -> Result<Arc<TrustedProxyMatcher>, Box<dyn std::error::Error>> {
    let trusted_proxy_cidrs_raw = std::env::var("FLAPJACK_TRUSTED_PROXY_CIDRS").ok();
    let matcher = Arc::new(
        TrustedProxyMatcher::from_optional_csv(trusted_proxy_cidrs_raw.as_deref())
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?,
    );
    if matcher.is_empty() {
        tracing::info!(
            "Trusted proxy header forwarding disabled (set FLAPJACK_TRUSTED_PROXY_CIDRS to CIDRs to enable)"
        );
    } else if trusted_proxy_cidrs_raw.is_some() {
        tracing::info!(
            trusted_proxy_ranges = matcher.len(),
            "Trusted proxy header forwarding enabled via FLAPJACK_TRUSTED_PROXY_CIDRS"
        );
    } else {
        tracing::info!(
            trusted_proxy_ranges = matcher.len(),
            default_trusted_proxy_cidrs = DEFAULT_TRUSTED_PROXY_CIDRS,
            "Trusted proxy header forwarding enabled with secure defaults"
        );
    }
    Ok(matcher)
}

fn initialize_analytics_cluster(node_config: &NodeConfig, peer_credential: Option<String>) {
    if let Some(cluster_client) =
        analytics_cluster::AnalyticsClusterClient::new(node_config, peer_credential)
    {
        analytics_cluster::set_global_cluster(cluster_client);
        tracing::info!(
            "[HA-analytics] Cluster analytics enabled: fan-out to {} peers",
            node_config.peers.len()
        );
    }
}

fn initialize_replication(
    node_config: &NodeConfig,
    peer_credential: Option<String>,
    data_dir: &Path,
) -> Option<Arc<ReplicationManager>> {
    if node_config.has_replication_intent() {
        tracing::info!("Replication enabled: {} peers", node_config.peers.len());
        let repl =
            ReplicationManager::new(node_config.clone(), peer_credential, data_dir.to_path_buf());
        flapjack_replication::set_global_manager(Arc::clone(&repl));
        Some(repl)
    } else {
        tracing::info!("Replication disabled (no peers in node.json)");
        None
    }
}

fn resolve_advertised_origin(node_config: &NodeConfig) -> Result<String, String> {
    if let Some(advertise_addr) = node_config.advertise_addr.as_deref() {
        return NodeConfig::normalize_peer_addr(advertise_addr).ok_or_else(|| {
            "FLAPJACK_ADVERTISE_ADDR must be a safe non-wildcard HTTP or HTTPS origin".to_string()
        });
    }

    let bind_candidate = if node_config.bind_addr.contains("://") {
        node_config.bind_addr.clone()
    } else {
        format!("http://{}", node_config.bind_addr)
    };
    NodeConfig::normalize_peer_addr(&bind_candidate).ok_or_else(|| {
        "bootstrap join requires FLAPJACK_ADVERTISE_ADDR when FLAPJACK_BIND_ADDR is not a safe peer origin"
            .to_string()
    })
}

fn with_bootstrap_auth(
    request: reqwest::RequestBuilder,
    admin_key: Option<&str>,
) -> reqwest::RequestBuilder {
    match admin_key {
        Some(key) => request
            .header("x-algolia-api-key", key)
            .header("x-algolia-application-id", REPLICATION_PEER_APPLICATION_ID),
        None => request,
    }
}

async fn bootstrap_join_with_client(
    client: &reqwest::Client,
    node_config: &mut NodeConfig,
    replication_manager: &ReplicationManager,
    admin_key: Option<&str>,
) -> Result<(), String> {
    let admin_key = admin_key.ok_or_else(|| {
        "bootstrap join requires an admin API key because runtime membership mutation is not exposed in no-auth mode"
            .to_string()
    })?;
    let bootstrap_peer = node_config
        .bootstrap_peer
        .clone()
        .ok_or_else(|| "bootstrap peer is not configured".to_string())?;
    let advertised_origin = resolve_advertised_origin(node_config)?;
    let add_response = with_bootstrap_auth(
        client
            .post(format!("{bootstrap_peer}/internal/cluster/peers"))
            .json(&AddPeerRequest {
                node_id: node_config.node_id.clone(),
                addr: advertised_origin,
            }),
        Some(admin_key),
    )
    .send()
    .await
    .map_err(|error| format!("bootstrap peer registration failed: {error}"))?;
    if !add_response.status().is_success() {
        return Err(format!(
            "bootstrap peer rejected registration with {}",
            add_response.status()
        ));
    }

    let status_response = with_bootstrap_auth(
        client.get(format!("{bootstrap_peer}/internal/cluster/status")),
        Some(admin_key),
    )
    .send()
    .await
    .map_err(|error| format!("bootstrap peer status request failed: {error}"))?;
    if !status_response.status().is_success() {
        return Err(format!(
            "bootstrap peer status request returned {}",
            status_response.status()
        ));
    }
    let status = status_response
        .json::<ClusterStatusResponse>()
        .await
        .map_err(|error| format!("bootstrap peer returned invalid cluster status: {error}"))?;
    let peers = merge_bootstrap_membership(node_config, &bootstrap_peer, status)?;

    replication_manager.replace_peers(peers.clone())?;
    node_config.peers = peers;
    Ok(())
}

fn merge_bootstrap_membership(
    node_config: &NodeConfig,
    bootstrap_peer: &str,
    status: ClusterStatusResponse,
) -> Result<Vec<PeerConfig>, String> {
    let ClusterStatusResponse::Ha(status) = status else {
        return Err("bootstrap peer reported replication disabled".to_string());
    };

    let mut members = BTreeMap::new();
    insert_bootstrap_member(
        &mut members,
        &node_config.node_id,
        &status.node_id,
        bootstrap_peer,
    )?;
    for peer in status.peers {
        let normalized_addr = NodeConfig::normalize_peer_addr(&peer.addr).ok_or_else(|| {
            format!(
                "bootstrap status contains unsafe address for '{}': {}",
                peer.peer_id, peer.addr
            )
        })?;
        insert_bootstrap_member(
            &mut members,
            &node_config.node_id,
            &peer.peer_id,
            &normalized_addr,
        )?;
    }
    if members.is_empty() {
        return Err("bootstrap status contains no remote members".to_string());
    }

    Ok(members
        .into_iter()
        .map(|(node_id, addr)| PeerConfig { node_id, addr })
        .collect())
}

fn insert_bootstrap_member(
    members: &mut BTreeMap<String, String>,
    local_node_id: &str,
    member_node_id: &str,
    member_addr: &str,
) -> Result<(), String> {
    let member_node_id = member_node_id.trim();
    if member_node_id.is_empty() {
        return Err("bootstrap status contains a blank node_id".to_string());
    }
    if member_node_id == local_node_id {
        return Ok(());
    }
    crate::analytics_cluster::validate_authenticated_query_peer_transport(
        member_node_id,
        member_addr,
    )
    .map_err(|message| format!("bootstrap status rejected peer: {message}"))?;
    if let Some(existing_addr) = members.get(member_node_id) {
        if existing_addr != member_addr {
            return Err(format!(
                "bootstrap status contains conflicting addresses for '{member_node_id}'"
            ));
        }
        return Ok(());
    }
    members.insert(member_node_id.to_string(), member_addr.to_string());
    Ok(())
}

/// Initializes S3 snapshot configuration and restores any existing remote snapshots.
async fn initialize_s3(
    data_dir: &Path,
    manager: &Arc<IndexManager>,
    mutation_fence: &pause_registry::GlobalMutationFence,
) -> Result<(Option<flapjack::index::s3::S3Config>, Option<u64>), std::io::Error> {
    if let Some(mut config) =
        flapjack::index::ha_log::HaLogConfig::from_env().map_err(std::io::Error::other)?
    {
        config
            .prepare_registrations(data_dir)
            .map_err(std::io::Error::other)?;
        for (tenant, error) in flapjack::index::snapshot::cleanup_ha_work_files(data_dir)
            .map_err(std::io::Error::other)?
        {
            config.hold_startup_index(&tenant, error);
        }
        crate::ha_log::reject_pending_settings(manager).map_err(std::io::Error::other)?;
        crate::ha_log::restore_empty_indexes(manager, &mut config)
            .await
            .map_err(std::io::Error::other)?;
        crate::ha_log::prepare_startup_families(manager, &mut config)
            .map_err(std::io::Error::other)?;
        let s3 = config.s3.clone();
        let startup_rebuild =
            flapjack::index::ha_log::StartupRebuildWatch::capture(data_dir, &config);
        manager
            .enable_ha_log(config)
            .await
            .map_err(std::io::Error::other)?;
        if startup_rebuild.claim_restart() {
            return Err(std::io::Error::other(
                crate::startup_rebuild::StartupRebuildRestart,
            ));
        }
        let interval = std::env::var("FLAPJACK_SNAPSHOT_INTERVAL")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(60);
        return Ok((Some(s3), Some(interval)));
    }
    if let Some(config) = flapjack::index::s3::S3Config::from_env() {
        if mutation_fence.status().await.is_none() {
            let _mutation_permit = mutation_fence.admit_mutation().await.map_err(|_| {
                std::io::Error::other("release mutation fence became active before S3 restore")
            })?;
            crate::background_tasks::auto_restore_from_s3(&config, manager).await;
        } else {
            tracing::info!("release mutation fence is active; skipping startup S3 restore");
        }
        let interval_secs: u64 = std::env::var("FLAPJACK_SNAPSHOT_INTERVAL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        Ok((Some(config), Some(interval_secs).filter(|secs| *secs > 0)))
    } else {
        Ok((None, None))
    }
}

/// Initializes the analytics subsystem: config, event collector, and query engine.
fn initialize_analytics_subsystem(
    api_profile: crate::api_profile::ApiProfile,
) -> Result<
    (
        AnalyticsConfig,
        Arc<AnalyticsCollector>,
        Arc<AnalyticsQueryEngine>,
    ),
    String,
> {
    let config = AnalyticsConfig::from_env();
    validate_profile_analytics_config(api_profile, &config)?;
    let collector = AnalyticsCollector::new(config.clone());
    let engine = Arc::new(AnalyticsQueryEngine::new(config.clone()));

    if config.enabled {
        flapjack::analytics::init_global_collector(Arc::clone(&collector));
        tracing::info!(
            "[analytics] Analytics enabled (flush every {}s, retain {}d)",
            config.flush_interval_secs,
            config.retention_days
        );
    } else {
        tracing::info!("[analytics] Analytics disabled");
    }
    Ok((config, collector, engine))
}

fn validate_profile_analytics_config(
    api_profile: crate::api_profile::ApiProfile,
    analytics_config: &AnalyticsConfig,
) -> Result<(), String> {
    if api_profile == crate::api_profile::ApiProfile::PaidBetaV5 {
        flapjack::analytics::config::validate_paid_beta_v5_analytics_config(
            analytics_config.enabled,
            analytics_config.flush_interval_secs,
            analytics_config.retention_days,
        )
    } else {
        Ok(())
    }
}

/// Initializes per-tenant usage persistence and restores counters from disk.
fn initialize_usage_persistence(
    data_dir: &Path,
    usage_counters: &Arc<DashMap<String, TenantUsageCounters>>,
    persistence_mode: StartupPersistenceMode,
) -> Option<Arc<UsagePersistence>> {
    let persistence = match persistence_mode {
        StartupPersistenceMode::FenceActive => UsagePersistence::load_only(data_dir),
        StartupPersistenceMode::Ordinary => match UsagePersistence::new(data_dir) {
            Ok(persistence) => persistence,
            Err(error) => {
                tracing::warn!(
                    "[usage] Could not initialise usage persistence directory: {}",
                    error
                );
                return None;
            }
        },
    };
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    log_usage_reload_result(
        persistence.load_into_counters(&today, usage_counters),
        &today,
    );
    Some(Arc::new(persistence))
}

fn log_usage_reload_result(result: Result<bool, impl std::fmt::Display>, today: &str) {
    match result {
        Ok(true) => tracing::info!(
            "[usage] Reloaded today's usage counters from disk (date={})",
            today
        ),
        Ok(false) => tracing::info!(
            "[usage] No snapshot for today (date={}); starting fresh",
            today
        ),
        Err(e) => tracing::warn!("[usage] Failed to reload usage counters: {}", e),
    }
}

fn initialize_geoip(data_dir: &Path) -> Option<Arc<crate::geoip::GeoIpReader>> {
    let geoip_path = std::env::var("FLAPJACK_GEOIP_DB")
        .unwrap_or_else(|_| format!("{}/GeoLite2-City.mmdb", data_dir.to_string_lossy()));
    let reader = crate::geoip::GeoIpReader::new(Path::new(&geoip_path));
    if reader.is_some() {
        tracing::info!("[geoip] GeoIP database loaded from {}", geoip_path);
    } else {
        tracing::info!(
            "[geoip] GeoIP unavailable (no database at {}). IP geolocation disabled.",
            geoip_path
        );
    }
    reader.map(Arc::new)
}

async fn initialize_notification_service() -> Option<Arc<NotificationService>> {
    let service = Arc::new(NotificationService::new_from_env().await);
    init_global_notifier(Arc::clone(&service));
    if service.is_enabled() {
        tracing::info!("[notifications] Notification service ready");
    }
    Some(service)
}

/// Build the shared AppState once infrastructure, auth, and startup timing are ready.
pub(crate) fn initialize_state(
    infrastructure: &InfrastructureState,
    key_store: Option<Arc<KeyStore>>,
    data_dir: &str,
    startup_start: Instant,
) -> Result<Arc<AppState>, Box<dyn std::error::Error>> {
    Ok(Arc::new(AppState {
        manager: Arc::clone(&infrastructure.manager),
        key_store: key_store.clone(),
        replication_manager: infrastructure.replication_manager.clone(),
        ssl_manager: infrastructure
            .managed_ssl
            .as_ref()
            .and_then(|configured| configured.manager.clone()),
        analytics_engine: Some(Arc::clone(&infrastructure.analytics_engine)),
        recommend_config: RecommendConfig::from_env(),
        experiment_store: Some(Arc::new(match infrastructure.startup_persistence_mode {
            StartupPersistenceMode::FenceActive => ExperimentStore::load_only(Path::new(data_dir))?,
            StartupPersistenceMode::Ordinary => ExperimentStore::new(Path::new(data_dir))?,
        })),
        dictionary_manager: Arc::clone(&infrastructure.dictionary_manager),
        metrics_state: infrastructure.metrics_state.clone(),
        usage_counters: Arc::clone(&infrastructure.usage_counters),
        usage_persistence: infrastructure.usage_persistence.clone(),
        paused_indexes: pause_registry::PausedIndexes::new(),
        global_mutation_fence: infrastructure.global_mutation_fence.clone(),
        geoip_reader: infrastructure.geoip_reader.clone(),
        notification_service: infrastructure.notification_service.clone(),
        migration_runner: Arc::new(crate::handlers::migration::MigrationJobRunner::new(
            Arc::clone(&infrastructure.manager),
            infrastructure.replication_manager.clone(),
            crate::handlers::migration::DEFAULT_ASYNC_MIGRATION_CAPACITY,
        )),
        bulk_replace_max_bytes: crate::handlers::migration::bulk_replace::configured_bulk_cap(
            crate::handlers::migration::spool::SpoolLimits::default().max_bytes_per_job,
        )?,
        start_time: startup_start,
        conversation_store: ConversationStore::default_shared(),
        embedder_store: Arc::new(crate::embedder_store::EmbedderStore::new()),
        idempotency_cache: Arc::new(match infrastructure.startup_persistence_mode {
            StartupPersistenceMode::FenceActive => {
                crate::idempotency::IdempotencyCache::from_env_with_data_dir_load_only(Path::new(
                    data_dir,
                ))
            }
            StartupPersistenceMode::Ordinary => {
                crate::idempotency::IdempotencyCache::from_env_with_data_dir(Path::new(data_dir))
            }
        }),
        background_task_health: Arc::new(crate::background_tasks::BackgroundTaskHealth::default()),
    }))
}

#[cfg(test)]
mod tests {
    use super::{log_startup_summary, validate_profile_analytics_config, StartupSummary};
    use crate::api_profile::ApiProfile;
    use flapjack::analytics::config::PBV5_MIN_ANALYTICS_RETENTION_DAYS;
    use flapjack::analytics::AnalyticsConfig;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    #[serial_test::serial]
    async fn slice3_runtime_snapshot_duty_keeps_scheduler_available_without_boot_interval() {
        use crate::test_helpers::{EnvVarRestoreGuard, ENV_MUTEX};
        let _env = ENV_MUTEX.lock().unwrap();
        let _ha = EnvVarRestoreGuard::set("FLAPJACK_HA_S3_LOG", "1");
        let _bucket = EnvVarRestoreGuard::set("FLAPJACK_S3_BUCKET", "local-scheduler-test");
        let _region = EnvVarRestoreGuard::set("FLAPJACK_S3_REGION", "us-east-1");
        let _endpoint = EnvVarRestoreGuard::set("FLAPJACK_S3_ENDPOINT", "http://127.0.0.1:9");
        // Shared storage credentials are required even before registration.
        let _access = EnvVarRestoreGuard::set("AWS_ACCESS_KEY_ID", "local-test");
        let _secret = EnvVarRestoreGuard::set("AWS_SECRET_ACCESS_KEY", "local-test");
        let _identities = EnvVarRestoreGuard::set("FLAPJACK_HA_INDEX_IDENTITIES", "{}");
        for (configured, expected) in [(None, 60), (Some("0"), 60), (Some("7"), 7)] {
            let _interval = match configured {
                Some(value) => EnvVarRestoreGuard::set("FLAPJACK_SNAPSHOT_INTERVAL", value),
                None => EnvVarRestoreGuard::remove("FLAPJACK_SNAPSHOT_INTERVAL"),
            };
            let tmp = tempfile::tempdir().unwrap();
            let manager = flapjack::IndexManager::new(tmp.path());
            let fence = crate::pause_registry::GlobalMutationFence::open(tmp.path()).unwrap();
            // No registered indexes: no network calls are needed to boot an
            // engine that must accept future runtime snapshot duty changes.
            let (storage, interval) = super::initialize_s3(tmp.path(), &manager, &fence)
                .await
                .unwrap();
            assert!(storage.is_some());
            assert!(manager.ha_log().is_some());
            assert_eq!(
                interval,
                Some(expected),
                "configured interval {configured:?}"
            );
            manager.graceful_shutdown().await;
        }
    }

    #[derive(Clone)]
    struct TestWriter(Arc<Mutex<Vec<u8>>>);

    impl TestWriter {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(Vec::new())))
        }

        fn output(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for TestWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn paid_beta_v5_profile_enforces_enabled_retained_and_bounded_analytics() {
        let mut config = AnalyticsConfig::disabled();
        assert_eq!(
            validate_profile_analytics_config(ApiProfile::PaidBetaV5, &config),
            Err("paid_beta_v5 requires analytics to be enabled".to_string())
        );
        assert_eq!(
            validate_profile_analytics_config(ApiProfile::PaidBetaV4, &config),
            Ok(())
        );
        assert_eq!(
            validate_profile_analytics_config(ApiProfile::Full, &config),
            Ok(())
        );

        config.enabled = true;
        config.retention_days = PBV5_MIN_ANALYTICS_RETENTION_DAYS - 1;
        assert_eq!(
            validate_profile_analytics_config(ApiProfile::PaidBetaV5, &config),
            Err("paid_beta_v5 requires analytics retention of at least 30 days".to_string())
        );

        config.retention_days = PBV5_MIN_ANALYTICS_RETENTION_DAYS;
        assert_eq!(
            validate_profile_analytics_config(ApiProfile::PaidBetaV5, &config),
            Err(
                "paid_beta_v5 requires an analytics flush interval from 1 through 10 seconds"
                    .to_string()
            )
        );
        assert_eq!(
            validate_profile_analytics_config(ApiProfile::PaidBetaV4, &config),
            Ok(())
        );
        assert_eq!(
            validate_profile_analytics_config(ApiProfile::Full, &config),
            Ok(())
        );

        config.flush_interval_secs =
            flapjack::analytics::config::PBV5_MAX_ANALYTICS_FLUSH_INTERVAL_SECS;
        assert_eq!(
            validate_profile_analytics_config(ApiProfile::PaidBetaV5, &config),
            Ok(())
        );
    }

    /// TODO: Document startup_summary_struct_fields_reflect_values.
    #[test]
    fn startup_summary_struct_fields_reflect_values() {
        let summary = StartupSummary {
            s3_snapshots_enabled: true,
            s3_snapshot_interval_secs: Some(900),
            replication_peer_count: 4,
            ssl_enabled: true,
            analytics_enabled: false,
            geoip_enabled: true,
            vector_search_compiled: true,
            auth_enabled: false,
        };

        assert!(summary.s3_snapshots_enabled);
        assert_eq!(summary.s3_snapshot_interval_secs, Some(900));
        assert_eq!(summary.replication_peer_count, 4);
        assert!(summary.ssl_enabled);
        assert!(!summary.analytics_enabled);
        assert!(summary.geoip_enabled);
        assert!(summary.vector_search_compiled);
        assert!(!summary.auth_enabled);
    }
    /// TODO: Document log_startup_summary_emits_single_structured_info_event.
    #[test]
    fn log_startup_summary_emits_single_structured_info_event() {
        let summary = StartupSummary {
            s3_snapshots_enabled: true,
            s3_snapshot_interval_secs: Some(600),
            replication_peer_count: 2,
            ssl_enabled: true,
            analytics_enabled: true,
            geoip_enabled: false,
            vector_search_compiled: true,
            auth_enabled: true,
        };
        let writer = TestWriter::new();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_writer(writer.clone()),
        );

        tracing::subscriber::with_default(subscriber, || {
            log_startup_summary(&summary);
        });

        let output = writer.output();
        let lines: Vec<&str> = output.trim().lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "summary logger should emit exactly one event"
        );

        let parsed: Value = serde_json::from_str(lines[0]).expect("log line should be valid JSON");
        let fields = parsed
            .get("fields")
            .and_then(Value::as_object)
            .expect("JSON log should include fields object");

        assert_eq!(
            fields.get("message").and_then(Value::as_str),
            Some("[startup] Dependency status summary")
        );
        assert_eq!(
            fields.get("s3_snapshots_enabled").and_then(Value::as_bool),
            Some(true)
        );
        assert!(fields.contains_key("s3_snapshot_interval_secs"));
        assert_eq!(
            fields.get("replication_peer_count").and_then(Value::as_u64),
            Some(2)
        );
        assert_eq!(
            fields.get("ssl_enabled").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            fields.get("analytics_enabled").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            fields.get("geoip_enabled").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            fields
                .get("vector_search_compiled")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            fields.get("auth_enabled").and_then(Value::as_bool),
            Some(true)
        );
    }
}

#[cfg(test)]
#[path = "server_bootstrap_tests.rs"]
pub(crate) mod server_bootstrap_tests;
