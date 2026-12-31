use std::net::SocketAddr;
use std::path::PathBuf;

use rxrpl_amendment::{AmendmentConfig, Feature, FeatureRegistry};
use serde::Deserialize;

use crate::error::ConfigError;

/// Top-level node configuration.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct NodeConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub peer: PeerConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub validators: ValidatorConfig,
    #[serde(default)]
    pub validator_identity: ValidatorIdentityConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub genesis: GenesisConfig,
    #[serde(default)]
    pub cluster: ClusterConfig,
    #[serde(default)]
    pub reporting: ReportingConfig,
    #[serde(default)]
    pub amendments: AmendmentConfig,
    #[serde(default)]
    pub fee_vote: FeeVoteConfig,
}

impl NodeConfig {
    /// Validate and resolve an explicit standalone genesis list in ledger ID order.
    pub fn standalone_amendments<'a>(
        &self,
        registry: &'a FeatureRegistry,
    ) -> Result<Option<Vec<&'a Feature>>, ConfigError> {
        let Some(names) = &self.genesis.standalone_amendments else {
            return Ok(None);
        };
        if self.reporting.enabled {
            return Err(ConfigError::Invalid(
                "genesis.standalone_amendments requires standalone mode".into(),
            ));
        }
        if self.network.genesis_amendments_disabled {
            return Err(ConfigError::Invalid(
                "genesis.standalone_amendments conflicts with network.genesis_amendments_disabled"
                    .into(),
            ));
        }
        let mut features = Vec::with_capacity(names.len());
        for name in names {
            let feature = registry.get_by_name(name).ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "genesis.standalone_amendments: unknown amendment '{name}'"
                ))
            })?;
            features.push(feature);
        }
        features.sort_unstable_by_key(|feature| feature.id);
        features.dedup_by_key(|feature| feature.id);
        Ok(Some(features))
    }
}

/// Fee / reserve voting targets advertised at flag ledgers.
///
/// Mirrors rippled's `[voting]` config section. Each field is the value this
/// validator *wants* for the corresponding fee parameter. A `None` field means
/// "no preference" — the node votes for the current on-ledger value and never
/// pushes to change that parameter. With every field unset (the default), fee
/// voting is a complete no-op: no vote fields are added to validations and no
/// `SetFee` pseudo-transaction is ever produced, so a non-configured node is
/// byte-for-byte identical to one without fee voting at all.
///
/// Consensus note: a fee change only enacts when a super-majority of the UNL
/// agrees, so these targets must be coordinated across the trusted validator
/// set — a lone divergent target simply never reaches majority.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct FeeVoteConfig {
    /// Preferred base transaction fee, in drops (`sfBaseFeeDrops`).
    #[serde(default)]
    pub base_fee_drops: Option<u64>,
    /// Preferred account base reserve, in drops (`sfReserveBaseDrops`).
    #[serde(default)]
    pub reserve_base_drops: Option<u64>,
    /// Preferred owner reserve increment, in drops (`sfReserveIncrementDrops`).
    #[serde(default)]
    pub reserve_increment_drops: Option<u64>,
}

/// Reporting mode configuration.
///
/// When enabled, the node operates as a read-only reporting server that
/// receives validated ledgers from an upstream ETL source and serves
/// historical data via RPC. No consensus or P2P participation.
#[derive(Clone, Debug, Deserialize)]
pub struct ReportingConfig {
    /// Whether reporting mode is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// WebSocket URL of the upstream ETL source (e.g., a validating node).
    #[serde(default = "default_etl_source")]
    pub etl_source: String,
    /// URL to forward write requests (submit, etc.) to.
    #[serde(default = "default_forward_url")]
    pub forward_url: String,
}

fn default_etl_source() -> String {
    "ws://127.0.0.1:6006".into()
}

fn default_forward_url() -> String {
    "http://127.0.0.1:5005".into()
}

impl Default for ReportingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            etl_source: default_etl_source(),
            forward_url: default_forward_url(),
        }
    }
}

/// Server (RPC) configuration.
#[derive(Clone, Debug, Deserialize)]
pub struct ServerConfig {
    /// HTTP JSON-RPC bind address.
    #[serde(default = "default_rpc_addr")]
    pub bind: SocketAddr,
    /// Dedicated WebSocket bind address. rippled convention exposes the WS
    /// API on a separate port (`port_ws_public`) from the HTTP RPC port.
    #[serde(default = "default_ws_addr")]
    pub ws_bind: Option<SocketAddr>,
    /// Admin IP addresses (for admin RPC methods).
    #[serde(default)]
    pub admin_ips: Vec<String>,
}

fn default_rpc_addr() -> SocketAddr {
    "127.0.0.1:5005".parse().unwrap()
}

fn default_ws_addr() -> Option<SocketAddr> {
    Some("0.0.0.0:6006".parse().unwrap())
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: default_rpc_addr(),
            ws_bind: default_ws_addr(),
            admin_ips: vec!["127.0.0.1".into()],
        }
    }
}

/// Peer-to-peer networking configuration.
#[derive(Clone, Debug, Deserialize)]
pub struct PeerConfig {
    /// Peer protocol listen port.
    #[serde(default = "default_peer_port")]
    pub port: u16,
    /// Maximum number of peer connections.
    #[serde(default = "default_max_peers")]
    pub max_peers: usize,
    /// Outbound slots an inbound peer may never occupy (eclipse-attack resistance).
    #[serde(default = "default_reserved_outbound_slots")]
    pub reserved_outbound_slots: usize,
    /// Max simultaneous peers sharing one remote IP (eclipse-attack resistance).
    #[serde(default = "default_max_peers_per_ip")]
    pub max_peers_per_ip: usize,
    /// Bootstrap peer addresses.
    #[serde(default = "default_seeds")]
    pub seeds: Vec<String>,
    /// Fixed peers (always connect to these).
    #[serde(default)]
    pub fixed_peers: Vec<String>,
    /// Hex seed for deterministic node identity. If None, a random identity is generated.
    #[serde(default)]
    pub node_seed: Option<String>,
    /// Enable TLS for P2P connections (default: true).
    #[serde(default = "default_tls_enabled")]
    pub tls_enabled: bool,
}

fn default_tls_enabled() -> bool {
    true
}

fn default_peer_port() -> u16 {
    51235
}

fn default_max_peers() -> usize {
    21
}

fn default_reserved_outbound_slots() -> usize {
    6
}

fn default_max_peers_per_ip() -> usize {
    2
}

fn default_seeds() -> Vec<String> {
    Vec::new()
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            port: default_peer_port(),
            max_peers: default_max_peers(),
            reserved_outbound_slots: default_reserved_outbound_slots(),
            max_peers_per_ip: default_max_peers_per_ip(),
            seeds: default_seeds(),
            fixed_peers: Vec::new(),
            node_seed: None,
            tls_enabled: true,
        }
    }
}

/// Database configuration.
#[derive(Clone, Debug, Deserialize)]
pub struct DatabaseConfig {
    /// Data directory path.
    #[serde(default = "default_data_dir")]
    pub path: PathBuf,
    /// Node store backend ("rocksdb" or "memory").
    #[serde(default = "default_backend")]
    pub backend: String,
    /// Number of most-recent ledgers to retain. Older ledger data is pruned.
    /// Set to 0 to keep all history (no pruning). Default: 2000.
    #[serde(default = "default_online_delete")]
    pub online_delete: u32,
    /// When true, automatic pruning is disabled and deletion only happens
    /// when triggered via the `can_delete` RPC command. Default: false.
    #[serde(default)]
    pub advisory_delete: bool,
    /// Shard store configuration for ledger history sharding.
    #[serde(default)]
    pub shard: ShardConfig,
}

/// Shard store configuration.
#[derive(Clone, Debug, Deserialize)]
pub struct ShardConfig {
    /// Whether the shard store is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Directory path for shard data.
    #[serde(default = "default_shard_path")]
    pub path: String,
    /// Maximum number of shards to store locally.
    #[serde(default = "default_max_shards")]
    pub max_shards: u32,
}

fn default_shard_path() -> String {
    "data/shards".into()
}

fn default_max_shards() -> u32 {
    10
}

impl Default for ShardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: default_shard_path(),
            max_shards: default_max_shards(),
        }
    }
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}

fn default_backend() -> String {
    "memory".into()
}

fn default_online_delete() -> u32 {
    2000
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: default_data_dir(),
            backend: default_backend(),
            online_delete: default_online_delete(),
            advisory_delete: false,
            shard: ShardConfig::default(),
        }
    }
}

/// Validator configuration.
#[derive(Clone, Debug, Deserialize)]
pub struct ValidatorConfig {
    /// Whether this node is a validator.
    #[serde(default)]
    pub enabled: bool,
    /// Trusted validator public keys.
    #[serde(default)]
    pub trusted: Vec<String>,
    /// Validator list sites (UNL providers).
    #[serde(default)]
    pub validator_list_sites: Vec<String>,
    /// Validator list public keys.
    #[serde(default)]
    pub validator_list_keys: Vec<String>,
    /// Validation quorum override. None = auto-compute from validator list size.
    #[serde(default)]
    pub quorum: Option<usize>,
    /// When true, the validation aggregator only counts validations whose
    /// signing key is in the trusted UNL. Default: true (mainnet behavior).
    /// Tests / isolated multi-node sims should set this to false because they
    /// run with no UNL configured.
    #[serde(default = "default_require_trusted")]
    pub require_trusted_validators: bool,
    /// Optional path to a file containing this validator's signing seed.
    /// On Unix the file MUST have mode 0o600 or loading is refused.
    #[serde(default)]
    pub seed_file: Option<PathBuf>,
}

fn default_require_trusted() -> bool {
    true
}

impl Default for ValidatorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            trusted: Vec::new(),
            validator_list_sites: Vec::new(),
            validator_list_keys: Vec::new(),
            quorum: None,
            require_trusted_validators: default_require_trusted(),
            seed_file: None,
        }
    }
}

/// Validator signing-identity configuration.
///
/// Distinct from [`ValidatorConfig`] (which configures the trusted-set / UNL
/// from the consumer side): this struct holds the **secrets used to sign
/// our own validations and manifest** when this node operates as a UNL
/// signatory.
///
/// Three mutually-exclusive ways to provide the identity:
/// 1. `master_secret` + `ephemeral_seed`: explicit two-key form.
/// 2. `validator_token`: rippled-style base64 bundle (manifest + ephemeral
///    secret) inline in the config.
/// 3. `validator_token_path`: filesystem path to a token file (mode 0600).
///
/// All fields default to `None`; an empty `ValidatorIdentityConfig` means
/// the node will operate as a non-signing observer (still useful for
/// follower mode and RPC-only nodes).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ValidatorIdentityConfig {
    /// Master seed (long-term key, kept offline ideally). Family seed
    /// (`sn...`) or 32-char hex.
    #[serde(default)]
    pub master_secret: Option<String>,
    /// Ephemeral signing seed (rotatable). Same encoding as `master_secret`.
    #[serde(default)]
    pub ephemeral_seed: Option<String>,
    /// Inline rippled-style validator token (base64 of JSON
    /// `{validation_secret_key, manifest}`).
    #[serde(default)]
    pub validator_token: Option<String>,
    /// Path to a file containing a rippled-style validator token.
    #[serde(default)]
    pub validator_token_path: Option<PathBuf>,
    /// Domain claim emitted in the manifest's `sfDomain` field.
    #[serde(default)]
    pub domain: Option<String>,
    /// Manifest sequence (monotonic). When rotating signing keys, must be
    /// strictly greater than any previously-published sequence.
    #[serde(default)]
    pub sequence: u32,
}

/// Network configuration.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct NetworkConfig {
    /// Network ID (0 = mainnet, 1 = testnet, etc.).
    #[serde(default)]
    pub network_id: u32,
    /// Selects the networked genesis (seq=1) layout to match rippled peers.
    /// `false` (default) builds the stock-rippled layout: master AccountRoot
    /// plus FeeSettings and Amendments (28 pre-activated). `true` builds the
    /// master-AccountRoot-only layout that rippled emits when started with
    /// `genesis_amendments_disabled = true` (the xrpl-confluence topology).
    /// Must match peers or cross-impl genesis hashes diverge.
    #[serde(default)]
    pub genesis_amendments_disabled: bool,
}

/// Cluster configuration.
///
/// Defines a set of trusted cluster peer nodes that share load-balancing
/// and fee information through TMCluster messages.
#[derive(Clone, Debug, Deserialize)]
pub struct ClusterConfig {
    /// Whether cluster mode is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Human-readable name for this cluster node.
    #[serde(default)]
    pub node_name: Option<String>,
    /// Public keys of trusted cluster members (hex-encoded).
    #[serde(default)]
    pub members: Vec<String>,
    /// Interval in seconds between cluster status broadcasts.
    #[serde(default = "default_cluster_broadcast_interval")]
    pub broadcast_interval_secs: u64,
}

fn default_cluster_broadcast_interval() -> u64 {
    5
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            node_name: None,
            members: Vec::new(),
            broadcast_interval_secs: default_cluster_broadcast_interval(),
        }
    }
}

/// Genesis ledger configuration.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct GenesisConfig {
    /// Genesis ledger hash (for network identification).
    #[serde(default)]
    pub ledger_hash: Option<String>,
    /// Complete list of amendment names to activate in a new standalone genesis.
    /// Omit for the stock genesis, or use an empty list to activate none.
    #[serde(default)]
    pub standalone_amendments: Option<Vec<String>>,
}
