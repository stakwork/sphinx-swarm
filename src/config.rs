use crate::conn::bitcoin::bitcoinrpc::BitcoinRPC;
use crate::conn::cln::hsmd::HsmdClient;
use crate::conn::cln::ClnRPC;
use crate::conn::lnd::lndrpc::LndRPC;
use crate::conn::proxy::ProxyAPI;
use crate::conn::relay::RelayAPI;
use crate::images::Image;
use crate::utils::{self, getenv};
use anyhow::Result;
use once_cell::sync::Lazy;
use rocket::tokio;
use rocket::tokio::sync::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

// ── Stack (config/user data) ────────────────────────────────────────

pub static STACK: Lazy<RwLock<Stack>> = Lazy::new(|| RwLock::new(Default::default()));

/// Read something from stack config. Lock held only for the duration of `f`.
pub async fn stack_read<F, T>(f: F) -> T
where
    F: FnOnce(&Stack) -> T,
{
    let stack = STACK.read().await;
    f(&stack)
}

/// Mutate stack config and save to disk. Lock held only for the duration of `f`.
pub async fn stack_write<F, T>(proj: &str, f: F) -> T
where
    F: FnOnce(&mut Stack) -> T,
{
    let mut stack = STACK.write().await;
    let result = f(&mut stack);
    put_config_file(proj, &stack).await;
    result
}

// ── ClientMap (live RPC connections) ────────────────────────────────

pub static CLIENTS: Lazy<RwLock<ClientMap>> = Lazy::new(|| RwLock::new(Default::default()));

pub struct ClientMap {
    pub bitcoind: HashMap<String, Arc<BitcoinRPC>>,
    pub lnd: HashMap<String, Arc<Mutex<LndRPC>>>,
    pub cln: HashMap<String, ClnRPC>,
    pub proxy: HashMap<String, ProxyAPI>,
    pub relay: HashMap<String, RelayAPI>,
    pub hsmd: HashMap<String, HsmdClient>,
}

impl Default for ClientMap {
    fn default() -> Self {
        Self {
            bitcoind: HashMap::new(),
            lnd: HashMap::new(),
            cln: HashMap::new(),
            proxy: HashMap::new(),
            relay: HashMap::new(),
            hsmd: HashMap::new(),
        }
    }
}

/// Read/clone something from the client map. Brief read lock on CLIENTS.
pub async fn clients_read<F, T>(f: F) -> T
where
    F: FnOnce(&ClientMap) -> T,
{
    let clients = CLIENTS.read().await;
    f(&clients)
}

/// Insert or remove a client. Brief write lock on CLIENTS.
pub async fn clients_write<F, T>(f: F) -> T
where
    F: FnOnce(&mut ClientMap) -> T,
{
    let mut clients = CLIENTS.write().await;
    f(&mut clients)
}

pub static GLOBAL_MEM_LIMIT: AtomicU64 = AtomicU64::new(0);

// ── Backwards-compat aliases (used during migration, remove in Phase 2) ─

/// Legacy State struct — wraps Stack + ClientMap for callers not yet migrated.
pub struct State {
    pub stack: Stack,
    pub clients: ClientMap,
}

impl Default for State {
    fn default() -> Self {
        Self {
            stack: Default::default(),
            clients: Default::default(),
        }
    }
}

/// Legacy alias so existing code that says `Clients` still compiles.
pub type Clients = ClientMap;

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct Stack {
    // "bitcoin" or "regtest"
    pub network: String,
    pub nodes: Vec<Node>,
    pub host: Option<String>, // root host for traefik (PRODUCTION)
    pub users: Vec<User>,
    pub jwt_key: String,
    pub ready: bool,
    pub ip: Option<String>,
    pub auto_update: Option<Vec<String>>,
    pub auto_restart: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_2b_domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_mem_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_services: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lightning_peers: Option<Vec<LightningPeer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssl_cert_last_modified: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub enum Role {
    Admin,
    SubAdmin,
    Super,
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct User {
    pub id: u32,
    pub username: String,
    pub pass_hash: String,
    pub pubkey: Option<String>,
    pub role: Role,
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct LightningPeer {
    pub alias: String,
    pub pubkey: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct SendSwarmDetailsBody {
    pub username: String,
    pub password: String,
    pub host: String,
    pub default_host: String,
    pub id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct UpdateChildSwarmPublicIpBody {
    pub public_ip: String,
    pub id: Option<String>,
    pub token: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct SendSwarmDetailsResponse {
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct ApiResponse {
    pub message: String,
    pub success: bool,
}

// optional node, could be external
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "place")]
pub enum Node {
    Internal(Image),
    External(ExternalNode),
}

impl Node {
    pub fn name(&self) -> String {
        match self {
            Node::Internal(n) => n.name(),
            Node::External(n) => n.name().clone(),
        }
    }
    pub fn host(&self) -> Option<String> {
        match self {
            Node::Internal(n) => n.host(),
            Node::External(n) => Some(n.url.clone()),
        }
    }
    pub fn as_internal(&self) -> Result<Image> {
        match self {
            Node::Internal(n) => Ok(n.clone()),
            Node::External(_n) => Err(anyhow::anyhow!("not an internal node".to_string())),
        }
    }
    pub fn as_external(&self) -> Result<ExternalNode> {
        match self {
            Node::Internal(_n) => Err(anyhow::anyhow!("not an external node".to_string())),
            Node::External(n) => Ok(n.clone()),
        }
    }
    pub fn is_ext_of_type(&self, typ: ExternalNodeType) -> bool {
        if let Ok(ext) = self.as_external() {
            if ext.kind == typ {
                return true;
            }
        }
        false
    }
    pub fn set_version(&mut self, version: &str) -> Result<()> {
        match self {
            Node::Internal(img) => {
                img.set_version(version);
                Ok(())
            }
            Node::External(_n) => Err(anyhow::anyhow!("not an internal node".to_string())),
        }
    }
    pub fn set_host(&mut self, host: &str) -> Result<()> {
        match self {
            Node::Internal(img) => {
                img.set_host(host);
                Ok(())
            }
            Node::External(_n) => Err(anyhow::anyhow!("not an internal node".to_string())),
        }
    }
}

impl Default for User {
    fn default() -> Self {
        let username = "admin";
        let default_password = getenv("PASSWORD").unwrap_or_else(|| {
            use rand::{distributions::Alphanumeric, Rng};
            let generated: String = rand::thread_rng()
                .sample_iter(&Alphanumeric)
                .take(24)
                .map(char::from)
                .collect();
            println!("[sphinx-swarm] Generated admin password (first boot): {}", generated);
            generated
        });
        let pass_hash =
            bcrypt::hash(default_password, bcrypt::DEFAULT_COST).expect("failed to bcrypt");
        Self {
            id: 1,
            username: username.to_string(),
            pass_hash,
            pubkey: None,
            role: Role::Admin,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub enum ExternalNodeType {
    Btc,
    Tribes,
    Meme,
    Postgres,
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct ExternalNode {
    #[serde(rename = "type")]
    pub kind: ExternalNodeType,
    pub name: String,
    pub url: String,
}

impl ExternalNode {
    pub fn name(&self) -> String {
        self.name.to_string()
    }
}

impl ExternalNode {
    pub fn new(name: &str, kind: ExternalNodeType, url: &str) -> Self {
        Self {
            name: name.to_string(),
            kind,
            url: url.to_string(),
        }
    }
}

async fn file_exists(file: &str) -> bool {
    let path = std::path::Path::new(&file);
    tokio::fs::metadata(path).await.is_ok()
}

const YAML: bool = true;

pub fn load_config_file_sync(project: &str) -> Result<Stack> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(load_config_file(project)),
        Err(_) => tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(load_config_file(project)),
    }
}

pub async fn load_config_file(project: &str) -> Result<Stack> {
    let path = format!("vol/{}/config.json", project);
    if !YAML {
        return Ok(utils::load_json(&path, Default::default()).await);
    }
    let yaml_path = format!("vol/{}/config.yaml", project);
    if file_exists(&path).await {
        // migrate to yaml
        let stack: Stack = utils::load_json(&path, Default::default()).await;
        // create the yaml version
        utils::put_yaml(&yaml_path, &stack).await;
        // delete the json version
        let _ = tokio::fs::remove_file(path).await;
        Ok(stack)
    } else {
        let s = match utils::load_yaml(&yaml_path, Stack::default()).await {
            Ok(s) => s,
            // e.g. a node whose image type was removed from the codebase:
            // drop just those nodes, rewrite the file, and carry on
            Err(e) => match load_stack_skipping_unknown_nodes(&yaml_path).await {
                Some(s) => s,
                None => return Err(e),
            },
        };
        Ok(s)
    }
}

/// Parse the stack YAML leniently: any node that no longer deserializes
/// (unknown image variant, etc.) is skipped, and the cleaned config is
/// written back to disk. Returns None if the file is broken in other ways.
async fn load_stack_skipping_unknown_nodes(yaml_path: &str) -> Option<Stack> {
    let data = tokio::fs::read(yaml_path).await.ok()?;
    let mut value: serde_yaml::Value = serde_yaml::from_slice(&data).ok()?;
    let nodes = value.get_mut("nodes")?.as_sequence_mut()?;
    let before = nodes.len();
    nodes.retain(|n| match serde_yaml::from_value::<Node>(n.clone()) {
        Ok(_) => true,
        Err(e) => {
            let name = n.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            log::warn!("skipping unknown node {:?} in config: {:?}", name, e);
            false
        }
    });
    if nodes.len() == before {
        return None;
    }
    let stack: Stack = serde_yaml::from_value(value).ok()?;
    utils::put_yaml(yaml_path, &stack).await;
    Some(stack)
}

pub async fn put_config_file(project: &str, rs: &Stack) {
    let ext = if YAML { "yaml" } else { "json" };
    let path = format!("vol/{}/config.{}", project, ext);
    if YAML {
        utils::put_yaml(&path, rs).await
    } else {
        utils::put_json(&path, rs).await
    }
}

/// Migrate an existing Stack config to include new required nodes.
/// Currently adds Quickwit and Vector to second-brain stacks that lack them.
/// This is safe to call on every startup — it's a no-op if the nodes already exist.
pub fn migrate_stack(stack: &mut Stack) {
    use crate::defaults::env_is_true;
    use crate::images::advisor::AdvisorImage;
    use crate::images::bifrost::BifrostImage;
    use crate::images::browser::BrowserImage;
    use crate::images::graphmindset::GraphMindsetImage;
    use crate::images::hermes::HermesImage;
        use crate::images::quickwit::QuickwitImage;
    use crate::images::vector::VectorImage;
    use crate::images::maple::{maple_configured, MapleImage, MAPLE_PROXY_VERSION};
    use crate::images::treasury::TreasuryImage;
    use crate::images::voice::{livekit_configured, VoiceImage};

    // Only migrate second-brain stacks
    let has_boltwall = stack.nodes.iter().any(|n| n.name() == "boltwall");
    if !env_is_true("SECOND_BRAIN_ONLY") && !has_boltwall {
        return;
    }

    let has_quickwit = stack.nodes.iter().any(|n| n.name() == "quickwit");
    let has_vector = stack.nodes.iter().any(|n| n.name() == "vector");
    let has_bifrost = stack.nodes.iter().any(|n| n.name() == "bifrost");
    let has_hermes = stack.nodes.iter().any(|n| n.name() == "hermes");
    let has_graphmindset = stack.nodes.iter().any(|n| n.name() == "graphmindset");

    log::info!("=> migrating stack: ensuring second-brain nodes and links");

    if !has_graphmindset {
        // The v2 frontend that serves `/` on the vanity domain (priority 2
        // shared-host router). Without it, the base domain falls through to
        // Traefik's default 404. host() prepends "graph." internally.
        let mut graphmindset = GraphMindsetImage::new("graphmindset", "latest", "3100");
        graphmindset.host(stack.host.clone());
        graphmindset.links(vec!["jarvis"]);
        stack
            .nodes
            .push(Node::Internal(Image::GraphMindset(graphmindset)));
        log::info!("=> added graphmindset node");
    }

    if !has_quickwit {
        let quickwit = QuickwitImage::new("quickwit", "latest");
        stack.nodes.push(Node::Internal(Image::Quickwit(quickwit)));
        log::info!("=> added quickwit node");
    }

    if !has_vector {
        let mut vector = VectorImage::new("vector", "latest-distroless-libc");
        vector.host(stack.host.clone());
        vector.links(vec!["quickwit", "boltwall"]);
        stack.nodes.push(Node::Internal(Image::Vector(vector)));
        log::info!("=> added vector node");
    }

    if !has_bifrost {
        // Links: boltwall (for the shared provisioning token), redis
        // (for the plugin's macaroon-enforcement state — see
        // gateway/plans/phases/phase-6-plugin-enforcement.md) and neo4j
        // (for the agent catalog — see gateway/plans/agent-catalog.md).
        let mut bifrost = BifrostImage::new("bifrost", "latest");
        bifrost.host(stack.host.clone());
        bifrost.links(vec!["boltwall", "redis", "neo4j"]);
        stack.nodes.push(Node::Internal(Image::Bifrost(bifrost)));
        log::info!("=> added bifrost node");
    }

    if !has_hermes {
        // Subscription proxy for OAuth-backed LLM providers. No links: it
        // talks only to the provider, and repo2graph reaches it by hostname.
        let hermes = HermesImage::new("hermes", "latest", "8645");
        stack.nodes.push(Node::Internal(Image::Hermes(hermes)));
        log::info!("=> added hermes node");
    }

    // aws-advisor (DevOps): only when DEVOPS=1 (or true) is in the swarm's .env, and only on a stack that runs
    // repo2graph (the agent it needs). A stack created before the gate existed gets the node here, on the
    // next start, exactly as a fresh stack would from graph_mindset_imgs. Private like neo4j: no host.
    let devops = matches!(std::env::var("DEVOPS").ok().as_deref(), Some("1") | Some("true"));
    let has_advisor = stack.nodes.iter().any(|n| n.name() == "advisor");
    let has_repo2graph = stack.nodes.iter().any(|n| n.name() == "repo2graph");
    if devops && !has_advisor && has_repo2graph {
        let mut advisor = AdvisorImage::new("advisor", "latest", "9034");
        advisor.links(vec!["repo2graph", "boltwall", "neo4j"]);
        stack.nodes.push(Node::Internal(Image::Advisor(advisor)));
        if let Some(list) = stack.auto_update.as_mut() {
            if !list.iter().any(|n| n == "advisor") {
                list.push("advisor".to_string());
            }
        }
        log::info!("=> added advisor node (DEVOPS=1)");
    }

    // The browser repo2graph's workflow steps drive (see images/browser.rs). Its
    // only client is repo2graph, so a stack without one gets none. The node is
    // built here once: `new` makes its secret path, and the next start finds the
    // node (and the path) in the saved config.
    let has_browser = stack.nodes.iter().any(|n| n.name() == "browser");
    if has_repo2graph && !has_browser {
        let browser = BrowserImage::new("browser", "latest", "3000");
        stack.nodes.push(Node::Internal(Image::Browser(browser)));
        if let Some(list) = stack.auto_update.as_mut() {
            if !list.iter().any(|n| n == "browser") {
                list.push("browser".to_string());
            }
        }
        log::info!("=> added browser node");
    }

    // The 1:1 voice service (see images/voice.rs), once the swarm's .env has
    // the central LiveKit's keys: without them it cannot start. Like the
    // browser, `new` makes its secret token and the saved config keeps it.
    let mut has_voice = stack.nodes.iter().any(|n| n.name() == "voice");
    if has_repo2graph && !has_voice && livekit_configured() {
        let mut voice = VoiceImage::new("voice", "latest", "8080");
        voice.links(vec!["repo2graph", "boltwall"]);
        stack.nodes.push(Node::Internal(Image::Voice(voice)));
        if let Some(list) = stack.auto_update.as_mut() {
            if !list.iter().any(|n| n == "voice") {
                list.push("voice".to_string());
            }
        }
        has_voice = true;
        log::info!("=> added voice node");
    }

    // Maple's inference proxy (see images/maple.rs), once the swarm's .env has
    // MAPLE_API_KEY. Pinned and kept out of auto_update. `new` makes its cache
    // secret and the saved config keeps it.
    let mut has_maple = stack.nodes.iter().any(|n| n.name() == "maple");
    if has_repo2graph && !has_maple && maple_configured() {
        let maple = MapleImage::new("maple", MAPLE_PROXY_VERSION, "8080");
        stack.nodes.push(Node::Internal(Image::Maple(maple)));
        has_maple = true;
        log::info!("=> added maple node");
    }

    // The treasury (see images/treasury.rs), the wallet strut sells paid public
    // runs through. Like the browser, its only client is repo2graph, so a stack
    // without one gets none. `new` makes its three tokens and the saved config
    // keeps them. Its volume holds the account's seed, so it joins the backups
    // when the stack has them.
    let mut has_treasury = stack.nodes.iter().any(|n| n.name() == "treasury");
    if has_repo2graph && !has_treasury {
        let treasury = TreasuryImage::new("treasury", "latest", "8095");
        stack.nodes.push(Node::Internal(Image::Treasury(treasury)));
        if let Some(list) = stack.auto_update.as_mut() {
            if !list.iter().any(|n| n == "treasury") {
                list.push("treasury".to_string());
            }
        }
        if let Some(list) = stack.backup_services.as_mut() {
            if !list.iter().any(|n| n == "treasury") {
                list.push("treasury".to_string());
            }
        }
        has_treasury = true;
        log::info!("=> added treasury node");
    }

    // Update existing Repo2Graph and Stakgraph links to include bifrost
    for node in &mut stack.nodes {
        match node {
            Node::Internal(Image::Repo2Graph(ref mut img)) => {
                if !img.links.contains(&"bifrost".to_string()) {
                    img.links.push("bifrost".to_string());
                }
                if !img.links.contains(&"jarvis".to_string()) {
                    img.links.push("jarvis".to_string());
                    log::info!("=> added jarvis link to repo2graph");
                }
                if !img.links.contains(&"hermes".to_string()) {
                    img.links.push("hermes".to_string());
                    log::info!("=> added hermes link to repo2graph");
                }
                // Existing swarms predate the repo2graph↔redis link; add
                // it on migration so REDIS_URL gets set. Idempotent.
                if !img.links.contains(&"redis".to_string()) {
                    img.links.push("redis".to_string());
                    log::info!("=> added redis link to repo2graph");
                }
                // The link is what gives repo2graph BROWSER_WS_URL, the
                // secret path and the browser's network. An existing
                // container gets them when it is next recreated, which its
                // next image update does.
                if !img.links.contains(&"browser".to_string()) {
                    img.links.push("browser".to_string());
                    log::info!("=> added browser link to repo2graph");
                }
                // The link gives strut STRUT_VOICE_URL and the shared token.
                if has_voice && !img.links.contains(&"voice".to_string()) {
                    img.links.push("voice".to_string());
                    log::info!("=> added voice link to repo2graph");
                }
                // The link gives strut MAPLE_BASE_URL and MAPLE_API_KEY.
                if has_maple && !img.links.contains(&"maple".to_string()) {
                    img.links.push("maple".to_string());
                    log::info!("=> added maple link to repo2graph");
                }
                // The link gives strut LIGHTNING_DAEMON_URL and the receive
                // and pay tokens.
                if has_treasury && !img.links.contains(&"treasury".to_string()) {
                    img.links.push("treasury".to_string());
                    log::info!("=> added treasury link to repo2graph");
                }
            }
            Node::Internal(Image::Stakgraph(ref mut img)) => {
                if !img.links.contains(&"bifrost".to_string()) {
                    img.links.push("bifrost".to_string());
                }
            }
            Node::Internal(Image::Bifrost(ref mut img)) => {
                if !img.links.contains(&"boltwall".to_string()) {
                    img.links.push("boltwall".to_string());
                }
                // Existing swarms predate the bifrost↔redis link; add
                // it on migration so the plugin can do Redis-backed
                // macaroon enforcement (phase 6). Idempotent: only
                // pushed if absent.
                if !img.links.contains(&"redis".to_string()) {
                    img.links.push("redis".to_string());
                }
                // Existing swarms predate the bifrost↔neo4j link; add
                // it on migration so the plugin can seed and serve the
                // agent catalog (gateway/plans/agent-catalog.md).
                // Without it NEO4J_PASSWORD is unset, the catalog
                // endpoints 503, and every agent shows as "traffic
                // only" in the dashboard. Idempotent.
                if !img.links.contains(&"neo4j".to_string()) {
                    img.links.push("neo4j".to_string());
                }
            }
            Node::Internal(Image::BoltWall(ref mut img)) => {
                if !img.links.contains(&"stakgraph".to_string()) {
                    img.links.push("stakgraph".to_string());
                }
                if !img.links.contains(&"repo2graph".to_string()) {
                    img.links.push("repo2graph".to_string());
                }
            }
            _ => {}
        }
    }
}

impl Stack {
    // remove sensitive data from Stack when sending over wire
    pub fn remove_tokens(&self) -> Stack {
        let nodes = self.nodes.iter().map(|n| match n {
            Node::External(e) => Node::External(e.clone()),
            Node::Internal(i) => match i.clone() {
                Image::Btc(mut b) => {
                    b.user = None;
                    b.pass = None;
                    Node::Internal(Image::Btc(b))
                }
                Image::Lnd(mut l) => {
                    l.unlock_password = "".to_string();
                    Node::Internal(Image::Lnd(l))
                }
                Image::Proxy(mut p) => {
                    p.store_key = None;
                    p.admin_token = None;
                    Node::Internal(Image::Proxy(p))
                }
                Image::Cln(c) => Node::Internal(Image::Cln(c)),
                Image::Relay(r) => Node::Internal(Image::Relay(r)),
                Image::Cache(c) => Node::Internal(Image::Cache(c)),
                Image::Neo4j(n) => Node::Internal(Image::Neo4j(n)),
                Image::Elastic(n) => Node::Internal(Image::Elastic(n)),
                Image::GraphMindset(gm) => Node::Internal(Image::GraphMindset(gm)),
                Image::Jarvis(j) => Node::Internal(Image::Jarvis(j)),
                Image::BoltWall(mut b) => {
                    b.session_secret = "".to_string();
                    Node::Internal(Image::BoltWall(b))
                }
                Image::Lss(l) => Node::Internal(Image::Lss(l)),
                Image::Broker(mut b) => {
                    b.seed = "".to_string();
                    Node::Internal(Image::Broker(b))
                }
                Image::Mixer(mut m) => {
                    m.push_workflow_key = None;
                    Node::Internal(Image::Mixer(m))
                }
                Image::Tribes(t) => Node::Internal(Image::Tribes(t)),
                Image::Config(c) => Node::Internal(Image::Config(c)),
                Image::Bot(mut b) => {
                    b.seed = "".to_string();
                    b.admin_token = "".to_string();
                    Node::Internal(Image::Bot(b))
                }
                Image::Builtin(b) => Node::Internal(Image::Builtin(b)),
                Image::Dufs(d) => Node::Internal(Image::Dufs(d)),
                Image::Tome(mut m) => {
                    m.jwt_secret = "".to_string();
                    Node::Internal(Image::Tome(m))
                }
                Image::Rqbit(r) => Node::Internal(Image::Rqbit(r)),
                Image::Llama(m) => Node::Internal(Image::Llama(m)),
                Image::Whisper(w) => Node::Internal(Image::Whisper(w)),
                Image::Whisker(mut w) => {
                    w.livekit_api_key = "".to_string();
                    w.livekit_api_secret = "".to_string();
                    Node::Internal(Image::Whisker(w))
                }
                Image::Runner(r) => Node::Internal(Image::Runner(r)),
                Image::Mongo(m) => Node::Internal(Image::Mongo(m)),
                Image::Jamie(c) => Node::Internal(Image::Jamie(c)),
                Image::Repo2Graph(r) => Node::Internal(Image::Repo2Graph(r)),
                Image::Redis(r) => Node::Internal(Image::Redis(r)),
                Image::Chrome(c) => Node::Internal(Image::Chrome(c)),
                Image::Stakgraph(p) => Node::Internal(Image::Stakgraph(p)),
                Image::Quickwit(q) => Node::Internal(Image::Quickwit(q)),
                Image::Vector(v) => Node::Internal(Image::Vector(v)),
                Image::Bifrost(b) => Node::Internal(Image::Bifrost(b)),
                Image::Hermes(h) => Node::Internal(Image::Hermes(h)),
                Image::Advisor(a) => Node::Internal(Image::Advisor(a)),
                Image::Browser(mut b) => {
                    b.ws_path = "".to_string();
                    Node::Internal(Image::Browser(b))
                }
                Image::Voice(mut v) => {
                    v.token = "".to_string();
                    Node::Internal(Image::Voice(v))
                }
                Image::Maple(mut m) => {
                    m.cache_root = "".to_string();
                    Node::Internal(Image::Maple(m))
                }
                Image::Treasury(mut t) => {
                    t.admin_token = "".to_string();
                    t.receive_token = "".to_string();
                    t.pay_token = "".to_string();
                    Node::Internal(Image::Treasury(t))
                }
            },
        });
        Stack {
            network: self.network.clone(),
            nodes: nodes.collect(),
            host: self.host.clone(),
            users: vec![],
            jwt_key: "".to_string(),
            ready: self.ready,
            ip: self.ip.clone(),
            auto_update: self.auto_update.clone(),
            auto_restart: self.auto_restart.clone(),
            custom_2b_domain: self.custom_2b_domain.clone(),
            global_mem_limit: self.global_mem_limit,
            backup_services: self.backup_services.clone(),
            backup_files: self.backup_files.clone(),
            lightning_peers: self.lightning_peers.clone(),
            ssl_cert_last_modified: self.ssl_cert_last_modified.clone(),
            instance_id: self.instance_id.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
struct GbmRes {
    global_mem_limit: u64,
}
pub fn set_global_mem_limit(gbm: u64) -> Result<String> {
    log::info!("Set Global Memory Limit ===> {:?}", gbm);
    use std::sync::atomic::Ordering;
    GLOBAL_MEM_LIMIT.store(gbm, Ordering::Relaxed);
    Ok(serde_json::to_string(&GbmRes {
        global_mem_limit: gbm,
    })?)
}

#[cfg(test)]
mod migrate_tests {
    use super::*;
    use crate::images::boltwall::BoltwallImage;
    use crate::images::repo2graph::Repo2GraphImage;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn graph_mindset_stack() -> Stack {
        let mut stack = Stack::default();
        stack.nodes.push(Node::Internal(Image::BoltWall(BoltwallImage::new("boltwall", "latest", "8444"))));
        stack.nodes.push(Node::Internal(Image::Repo2Graph(Repo2GraphImage::new("repo2graph", "latest", "3355"))));
        stack.auto_update = Some(vec!["repo2graph".to_string()]);
        stack
    }

    #[tokio::test]
    async fn migration_adds_the_advisor_to_an_existing_stack_when_devops_is_set() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::set_var("DEVOPS", "1");
        let mut stack = graph_mindset_stack();
        migrate_stack(&mut stack);
        migrate_stack(&mut stack);
        std::env::remove_var("DEVOPS");
        let advisors: Vec<&Node> = stack.nodes.iter().filter(|n| n.name() == "advisor").collect();
        assert_eq!(advisors.len(), 1, "added once, idempotent: {:?}", stack.nodes.iter().map(|n| n.name()).collect::<Vec<_>>());
        match advisors[0] {
            Node::Internal(Image::Advisor(a)) => {
                assert!(a.links.contains(&"repo2graph".to_string()) && a.links.contains(&"neo4j".to_string()));
                assert!(a.api_token.is_some() && a.mcp_token.is_some() && a.callback_secret.is_some());
            }
            other => panic!("not an advisor image: {:?}", other),
        }
        assert!(stack.auto_update.as_ref().unwrap().contains(&"advisor".to_string()));
    }

    /// A stack saved before the browser existed. `Stack::default()` is today's
    /// preset, browser included, so take it back out.
    fn stack_before_the_browser() -> Stack {
        let mut stack = graph_mindset_stack();
        stack.nodes.retain(|n| n.name() != "browser");
        for node in &mut stack.nodes {
            if let Node::Internal(Image::Repo2Graph(r)) = node {
                r.links.retain(|l| l != "browser");
            }
        }
        stack
    }

    #[tokio::test]
    async fn migration_adds_the_browser_to_an_existing_stack() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        let mut stack = stack_before_the_browser();
        assert!(!stack.nodes.iter().any(|n| n.name() == "browser"));
        migrate_stack(&mut stack);

        let path = |stack: &Stack| -> String {
            let browsers: Vec<&Node> =
                stack.nodes.iter().filter(|n| n.name() == "browser").collect();
            assert_eq!(browsers.len(), 1, "added once");
            match browsers[0] {
                Node::Internal(Image::Browser(b)) => {
                    assert_eq!(b.version, "latest");
                    assert_eq!(b.port, "3000");
                    b.ws_path.clone()
                }
                other => panic!("not a browser image: {:?}", other),
            }
        };
        let first = path(&stack);
        assert_eq!(first.len(), 64);

        // what the stack binary does on every start: save, load, migrate again
        let saved = serde_json::to_string(&stack).unwrap();
        let mut stack: Stack = serde_json::from_str(&saved).unwrap();
        migrate_stack(&mut stack);
        assert_eq!(path(&stack), first, "a restart keeps the secret path");

        for node in stack.nodes.iter().filter(|n| n.name() == "repo2graph") {
            match node {
                Node::Internal(Image::Repo2Graph(r)) => {
                    let links: Vec<&String> =
                        r.links.iter().filter(|l| *l == "browser").collect();
                    assert_eq!(links.len(), 1, "linked once: {:?}", r.links);
                }
                other => panic!("not a repo2graph image: {:?}", other),
            }
        }
        let updates: Vec<&String> = stack
            .auto_update
            .as_ref()
            .unwrap()
            .iter()
            .filter(|n| *n == "browser")
            .collect();
        assert_eq!(updates.len(), 1, "auto-updated, listed once");
    }

    #[tokio::test]
    async fn migration_adds_no_browser_without_a_repo2graph() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        let mut stack = Stack::default();
        stack.nodes = vec![Node::Internal(Image::BoltWall(BoltwallImage::new(
            "boltwall", "latest", "8444",
        )))];
        migrate_stack(&mut stack);
        assert!(!stack.nodes.iter().any(|n| n.name() == "browser"));
    }

    #[tokio::test]
    async fn the_browser_path_is_not_sent_over_the_wire() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        let mut stack = stack_before_the_browser();
        migrate_stack(&mut stack);
        let sent = stack.remove_tokens();
        match sent.nodes.iter().find(|n| n.name() == "browser").unwrap() {
            Node::Internal(Image::Browser(b)) => assert_eq!(b.ws_path, ""),
            other => panic!("not a browser image: {:?}", other),
        }
    }

    #[tokio::test]
    async fn migration_leaves_the_stack_alone_without_devops() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        let mut stack = graph_mindset_stack();
        migrate_stack(&mut stack);
        assert!(!stack.nodes.iter().any(|n| n.name() == "advisor"));
    }

    /// A stack saved before the voice service existed.
    fn stack_before_voice() -> Stack {
        let mut stack = graph_mindset_stack();
        stack.nodes.retain(|n| n.name() != "voice");
        for node in &mut stack.nodes {
            if let Node::Internal(Image::Repo2Graph(r)) = node {
                r.links.retain(|l| l != "voice");
            }
        }
        stack
    }

    fn set_livekit_keys(on: bool) {
        for key in ["LIVEKIT_API_KEY", "LIVEKIT_API_SECRET"] {
            if on {
                std::env::set_var(key, "test");
            } else {
                std::env::remove_var(key);
            }
        }
    }

    fn voice_links(stack: &Stack) -> usize {
        stack
            .nodes
            .iter()
            .map(|n| match n {
                Node::Internal(Image::Repo2Graph(r)) => {
                    r.links.iter().filter(|l| *l == "voice").count()
                }
                _ => 0,
            })
            .sum()
    }

    #[tokio::test]
    async fn migration_adds_the_voice_service_once_livekit_is_configured() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        set_livekit_keys(true);
        let mut stack = stack_before_voice();
        migrate_stack(&mut stack);

        let token = |stack: &Stack| -> String {
            let voices: Vec<&Node> = stack.nodes.iter().filter(|n| n.name() == "voice").collect();
            assert_eq!(voices.len(), 1, "added once");
            match voices[0] {
                Node::Internal(Image::Voice(v)) => {
                    assert_eq!(v.version, "latest");
                    assert_eq!(v.port, "8080");
                    assert!(v.links.contains(&"repo2graph".to_string()));
                    assert!(v.links.contains(&"boltwall".to_string()));
                    v.token.clone()
                }
                other => panic!("not a voice image: {:?}", other),
            }
        };
        let first = token(&stack);
        assert_eq!(first.len(), 64);

        // what the stack binary does on every start: save, load, migrate again
        let saved = serde_json::to_string(&stack).unwrap();
        let mut stack: Stack = serde_json::from_str(&saved).unwrap();
        migrate_stack(&mut stack);
        set_livekit_keys(false);
        assert_eq!(token(&stack), first, "a restart keeps the token");

        let repo2graphs = stack.nodes.iter().filter(|n| n.name() == "repo2graph").count();
        assert_eq!(voice_links(&stack), repo2graphs, "every repo2graph linked once");
        let updates = stack.auto_update.as_ref().unwrap();
        assert_eq!(updates.iter().filter(|n| *n == "voice").count(), 1, "auto-updated, listed once");
    }

    #[tokio::test]
    async fn migration_adds_no_voice_service_without_the_livekit_keys() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        set_livekit_keys(false);
        let mut stack = stack_before_voice();
        migrate_stack(&mut stack);
        assert!(!stack.nodes.iter().any(|n| n.name() == "voice"));
        assert_eq!(voice_links(&stack), 0, "no link to a node that is not there");
    }

    #[tokio::test]
    async fn the_voice_token_is_not_sent_over_the_wire() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        set_livekit_keys(true);
        let mut stack = stack_before_voice();
        migrate_stack(&mut stack);
        set_livekit_keys(false);
        let sent = stack.remove_tokens();
        match sent.nodes.iter().find(|n| n.name() == "voice").unwrap() {
            Node::Internal(Image::Voice(v)) => assert_eq!(v.token, ""),
            other => panic!("not a voice image: {:?}", other),
        }
    }

    /// A second-brain stack saved before the treasury existed, backups on.
    /// (`Stack::default` builds the full stack, which now has one.)
    fn stack_before_treasury() -> Stack {
        let mut stack = graph_mindset_stack();
        stack.nodes.retain(|n| n.name() != "treasury");
        for node in &mut stack.nodes {
            if let Node::Internal(Image::Repo2Graph(r)) = node {
                r.links.retain(|l| l != "treasury");
            }
        }
        stack.backup_services = Some(vec!["boltwall".to_string(), "neo4j".to_string()]);
        stack
    }

    fn treasury_links(stack: &Stack) -> usize {
        stack
            .nodes
            .iter()
            .map(|n| match n {
                Node::Internal(Image::Repo2Graph(r)) => {
                    r.links.iter().filter(|l| *l == "treasury").count()
                }
                _ => 0,
            })
            .sum()
    }

    fn listed(list: &Option<Vec<String>>, name: &str) -> usize {
        list.iter().flatten().filter(|n| *n == name).count()
    }

    #[tokio::test]
    async fn migration_adds_the_treasury_to_an_existing_second_brain_stack_once() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        let mut stack = stack_before_treasury();
        assert!(!stack.nodes.iter().any(|n| n.name() == "treasury"));
        migrate_stack(&mut stack);

        let tokens = |stack: &Stack| -> (String, String, String) {
            let found: Vec<&Node> = stack.nodes.iter().filter(|n| n.name() == "treasury").collect();
            assert_eq!(found.len(), 1, "added once");
            match found[0] {
                Node::Internal(Image::Treasury(t)) => {
                    assert_eq!(t.version, "latest");
                    assert_eq!(t.port, "8095");
                    (t.admin_token.clone(), t.receive_token.clone(), t.pay_token.clone())
                }
                other => panic!("not a treasury image: {:?}", other),
            }
        };
        let first = tokens(&stack);
        assert_ne!(first.1, first.2, "receive and pay differ");

        // what the stack binary does on every start: save, load, migrate again
        let saved = serde_json::to_string(&stack).unwrap();
        let mut stack: Stack = serde_json::from_str(&saved).unwrap();
        migrate_stack(&mut stack);
        assert_eq!(tokens(&stack), first, "a restart keeps the tokens");

        let repo2graphs = stack.nodes.iter().filter(|n| n.name() == "repo2graph").count();
        assert_eq!(treasury_links(&stack), repo2graphs, "every repo2graph linked once");
        assert_eq!(listed(&stack.auto_update, "treasury"), 1, "auto-updated, listed once");
        assert_eq!(listed(&stack.backup_services, "treasury"), 1, "backed up, listed once");
    }

    #[tokio::test]
    async fn migration_turns_on_no_backups_for_the_treasury() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        let mut stack = stack_before_treasury();
        stack.backup_services = None;
        migrate_stack(&mut stack);
        assert!(stack.nodes.iter().any(|n| n.name() == "treasury"));
        assert_eq!(stack.backup_services, None, "a stack without backups keeps none");
    }

    #[tokio::test]
    async fn migration_adds_no_treasury_without_a_repo2graph() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        let mut stack = Stack::default();
        stack.nodes = vec![Node::Internal(Image::BoltWall(BoltwallImage::new(
            "boltwall", "latest", "8444",
        )))];
        stack.auto_update = Some(vec![]);
        stack.backup_services = Some(vec!["boltwall".to_string()]);
        migrate_stack(&mut stack);
        assert!(!stack.nodes.iter().any(|n| n.name() == "treasury"));
        assert_eq!(listed(&stack.auto_update, "treasury"), 0);
        assert_eq!(listed(&stack.backup_services, "treasury"), 0);
    }

    #[tokio::test]
    async fn the_treasury_tokens_are_not_sent_over_the_wire() {
        let _lock = ENV_LOCK.lock().unwrap();
        std::env::remove_var("DEVOPS");
        let mut stack = stack_before_treasury();
        migrate_stack(&mut stack);
        let sent = stack.remove_tokens();
        match sent.nodes.iter().find(|n| n.name() == "treasury").unwrap() {
            Node::Internal(Image::Treasury(t)) => {
                assert_eq!(t.admin_token, "");
                assert_eq!(t.receive_token, "");
                assert_eq!(t.pay_token, "");
            }
            other => panic!("not a treasury image: {:?}", other),
        }
    }
}

#[cfg(test)]
mod unknown_node_tests {
    use super::*;

    #[tokio::test]
    async fn unknown_nodes_are_dropped_and_file_rewritten() {
        let dir = std::env::temp_dir().join("swarm_unknown_node_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        let mut v = serde_yaml::to_value(Stack::default()).unwrap();
        let good = v["nodes"].as_sequence().unwrap().len();
        let mut bad = serde_yaml::Mapping::new();
        bad.insert("place".into(), "Internal".into());
        bad.insert("type".into(), "HiveRelay".into());
        v["nodes"].as_sequence_mut().unwrap().push(bad.into());
        std::fs::write(&path, serde_yaml::to_string(&v).unwrap()).unwrap();
        let p = path.to_str().unwrap();
        let s = load_stack_skipping_unknown_nodes(p).await.expect("lenient load");
        assert_eq!(s.nodes.len(), good);
        let again: Stack = serde_yaml::from_slice(&std::fs::read(p).unwrap()).unwrap();
        assert_eq!(again.nodes.len(), good);
    }
}
