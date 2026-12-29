//! The OPC UA north plugin: builds the server from `opcua_server`, the address space from the
//! devices, and copies tag-store changes into it.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use opcua::server::address_space::{AccessLevel, NodeType, VariableBuilder};
use opcua::server::{diagnostics::NamespaceMetadata, ServerBuilder, ServerEndpoint, ServerUserToken};
use opcua::types::{
    DataTypeId, EUInformation, ExtensionObject, LocalizedText, MessageSecurityMode, NodeId, ObjectId, QualifiedName,
    Range, UAString, VariableId, VariableTypeId, Variant,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use opentag_core::config::{Device, OpcUaServerCfg};
use opentag_core::store::Change;
use opentag_core::sync::lock;
use opentag_core::value::TagValue;
use opentag_north::plugin::{NorthContext, NorthError, NorthPlugin};

use crate::address::{plan_device, DevicePlan, VarPlan};
use crate::auth::Authenticator;
use crate::client_rates::ItemRates;
use crate::clientwrite::{ClientWrites, TagWriter, User};
use crate::conditions::{self, Conditions, Sources, WithConditionsBuilder};
use crate::config::{policy_of, split_endpoint, users_of, write_roles_of, USER_ANONYMOUS};
use crate::manager::{tag_node_manager, TagNodeManager};
use crate::status::OpcUaStatus;
use crate::translate::IndexedTags;
use crate::values::{default_array, default_variant, shaped_value, unece_unit_id};

/// Largest array in a request (a Read, CreateMonitoredItems or TranslateBrowsePaths of many nodes).
const MAX_ARRAY_LENGTH: usize = 100_000;
/// Largest request or response message: 16 MiB.
const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

/// Where a tag's variable lives.
#[derive(Debug, Clone)]
pub(crate) struct Var {
    node: NodeId,
    data_type: DataTypeId,
    /// the shape of an array tag (D-471)
    dims: Option<Vec<u32>>,
}

pub struct OpcUaNorth {
    cfg: OpcUaServerCfg,
    /// The devices the address space is built from, shared with the other agents of the node.
    devices: std::sync::Arc<Vec<Device>>,
    users: Vec<(String, String)>,
    /// A listener the caller has already bound: the server accepts on it instead of binding the endpoint's
    /// port itself. A caller that picks a free port first and hands it over later (tests did) can lose it
    /// to another socket in between.
    listener: std::sync::Arc<std::sync::Mutex<Option<tokio::net::TcpListener>>>,
    status: OpcUaStatus,
    /// The `ServiceLevel` the server shows, which its owner may change while it runs (a node of a redundant pair:
    /// high on the active node, low on the standby, RFC 0003 §9). 255 without a pair.
    service_level: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// The alarms of the node, shown as Alarms and Conditions events (`None`: no alarms are served).
    alarms: Option<std::sync::Arc<opentag_alarms::Service>>,
    /// The retained conditions; the core node manager's method calls answer from them.
    conditions: std::sync::Arc<Conditions>,
    /// TranslateBrowsePathsToNodeIds answered from an index of the children of a big folder (D-600)
    path_index: bool,
    /// Dynamic tags (TAG-13, D-650): the engine's registry. `None`: this server has none, whatever the devices say.
    dynamic: Option<std::sync::Arc<opentag_core::dynamic::DynamicTags>>,
    /// Is a device worth waiting for (not demoted, not fenced)? A Read of a new dynamic tag waits only when it is.
    dynamic_gate: Option<crate::dynamic::Gate>,
    /// The intervals the clients ask for, for the devices with `scan_mode: client` (#111). `None`: they are told to nobody.
    client_rates: Option<std::sync::Arc<ItemRates>>,
    /// The way to the PLCs for what clients write (RFC 0002 phase 2). `None`: every variable is read-only.
    writer: Option<std::sync::Arc<dyn TagWriter>>,
}

impl OpcUaNorth {
    /// `env` resolves the user and password variable names (the values are never in a file).
    pub fn new(
        cfg: OpcUaServerCfg,
        devices: impl Into<std::sync::Arc<Vec<Device>>>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        cfg.validate()?;
        let users = users_of(&cfg, env)?;
        let status = OpcUaStatus::new(&cfg);
        Ok(Self {
            cfg,
            devices: devices.into(),
            users,
            listener: Default::default(),
            status,
            service_level: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(255)),
            alarms: None,
            conditions: Conditions::new(),
            path_index: true,
            dynamic: None,
            dynamic_gate: None,
            client_rates: None,
            writer: None,
        })
    }

    /// Tell `registry` how often the clients want the tags of the devices with `scan_mode: client` (#111, D-769). What this
    /// server asked for is gone when it stops.
    pub fn with_client_rates(mut self, registry: &std::sync::Arc<opentag_core::client_rates::ClientRates>) -> Self {
        self.client_rates = self.devices.iter().any(|d| d.client_tags() > 0).then(|| ItemRates::new(registry));
        self
    }

    /// Let clients write the tags that `writer` says can be written (RFC 0002 section 9).
    pub fn with_writer(mut self, writer: std::sync::Arc<dyn TagWriter>) -> Self {
        self.writer = Some(writer);
        self
    }

    /// Serve dynamic tags (TAG-13, D-650): a NodeId `Channel.Device.<address>[@type]` that is not in the address space makes a
    /// tag in `registry` on a device that has `dynamic_tags.enabled`. The registry is emptied when the server starts and stops.
    pub fn with_dynamic_tags(mut self, registry: std::sync::Arc<opentag_core::dynamic::DynamicTags>) -> Self {
        self.dynamic = Some(registry);
        self
    }

    /// Say which devices are worth waiting for: a Read of a new dynamic tag waits for its first value only when `gate(device)`.
    pub fn with_dynamic_gate(mut self, gate: crate::dynamic::Gate) -> Self {
        self.dynamic_gate = Some(gate);
        self
    }

    /// Leave TranslateBrowsePathsToNodeIds to the stack's own walk over every child of a folder (D-600): slow in a folder of
    /// thousands of tags, and the reference the tests compare the indexed answer with. Not for use on a node.
    #[doc(hidden)]
    pub fn without_path_index(mut self) -> Self {
        self.path_index = false;
        self
    }

    /// Serve the alarms of the node to OPC UA clients as Alarms and Conditions events (`docs/northbound/opcua-server`):
    /// `AlarmConditionType` events on the Server object and on the device folders, and `ConditionRefresh`. Read-only:
    /// the methods that would acknowledge or change a condition are refused.
    pub fn with_alarms(mut self, alarms: std::sync::Arc<opentag_alarms::Service>) -> Self {
        self.alarms = Some(alarms);
        self
    }

    /// Show the `ServiceLevel` held in `level`; the server follows it within a second. The default is 255.
    pub fn with_service_level(mut self, level: std::sync::Arc<std::sync::atomic::AtomicU8>) -> Self {
        self.service_level = level;
        self
    }

    /// The live numbers of this server (sessions, subscriptions, monitored items, refusals, the last error). Take it
    /// before `run`: it describes a server that failed to start as well.
    pub fn status(&self) -> OpcUaStatus {
        self.status.clone()
    }

    /// Serve on `listener`, bound by the caller (port 0 included). The endpoint in the configuration must
    /// still name the listener's port: it is what the server advertises to clients.
    pub fn with_listener(self, listener: tokio::net::TcpListener) -> Self {
        *lock(&self.listener) = Some(listener);
        self
    }

    /// The certificates of the X.509 users: the `.der` and `.pem` files of `<pki_dir>/users/` (`x509_users: true`), by name.
    /// A user logs in by signing with the key of one of them; the thumbprint is what the server compares.
    fn x509_files(&self) -> Vec<std::path::PathBuf> {
        if !self.cfg.x509_users {
            return Vec::new();
        }
        let dir = crate::trust::pki_root(&self.cfg).join("users");
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| matches!(e, "der" | "pem" | "crt"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
    }

    /// The first user token ids offered on an endpoint; the X.509 users only on an endpoint that signs (their proof is a
    /// signature made with the user's key under the endpoint's security policy).
    fn token_ids(&self, secure: bool, x509: &[std::path::PathBuf]) -> Vec<String> {
        let mut ids = Vec::new();
        if self.cfg.anonymous {
            ids.push(USER_ANONYMOUS.to_string());
        }
        ids.extend((0..self.users.len()).map(|i| format!("user{i}")));
        if secure {
            ids.extend((0..x509.len()).map(|i| format!("x509_{i}")));
        }
        ids
    }

    /// What clients write, when they may.
    fn client_writes(
        &self,
        stop: &CancellationToken,
        x509: &[std::path::PathBuf],
    ) -> Option<std::sync::Arc<ClientWrites>> {
        let writer = self.writer.clone()?;
        let names = self.users.iter().map(|(name, _)| name.clone());
        let by_password = names.zip(write_roles_of(&self.cfg)).enumerate();
        let mut users: std::collections::BTreeMap<String, User> =
            by_password.map(|(i, (name, role))| (format!("user{i}"), User { name, role })).collect();
        for (i, file) in x509.iter().enumerate() {
            let name = x509_name(file).to_string();
            let role = self.cfg.x509_write_roles.get(&name).cloned();
            users.insert(format!("x509_{i}"), User { name, role });
        }
        let pki = crate::trust::pki_root(&self.cfg);
        Some(std::sync::Arc::new(ClientWrites::new(writer, users, self.devices.clone(), &pki, stop.clone())))
    }

    fn build(
        &self,
        token: CancellationToken,
        writes: Option<&std::sync::Arc<ClientWrites>>,
        x509: &[std::path::PathBuf],
    ) -> Result<(opcua::server::Server, opcua::server::ServerHandle), String> {
        let cfg = &self.cfg;
        let (host, port, path) = split_endpoint(&cfg.endpoint)?;
        // the core node manager is the one that answers the methods of the condition types (ConditionRefresh), and it
        // must be asked first: the stack gives a Call to the first node manager that owns the method's NodeId
        let mut b = ServerBuilder::new()
            .without_node_managers()
            .with_node_manager(WithConditionsBuilder { conditions: self.conditions.clone() })
            .with_node_manager(opcua::server::diagnostics::DiagnosticsNodeManagerBuilder)
            .application_name(cfg.server_name.clone())
            .application_uri(cfg.application_uri.clone())
            .product_uri(cfg.application_uri.clone())
            .host(host)
            .discovery_urls(vec![cfg.advertised_endpoint.clone().unwrap_or_else(|| cfg.endpoint.clone())])
            .port(port)
            .diagnostics_enabled(true) // the counters behind the status; the Server/ServerDiagnostics nodes stay for users who may read them (none is given that right)
            .max_sessions(usize::try_from(cfg.max_sessions).unwrap_or(100))
            .max_session_timeout_ms(u64::try_from(cfg.max_session_timeout_s).unwrap_or(60).saturating_mul(1000))
            .with_node_manager(tag_node_manager(
                NamespaceMetadata { namespace_uri: cfg.namespace_uri.clone(), ..Default::default() },
                self.status.clone(),
                usize::try_from(cfg.max_monitored_items).unwrap_or(usize::MAX),
                self.path_index,
                self.dynamic.clone().filter(|_| self.devices.iter().any(Device::dynamic_enabled)).map(|registry| {
                    crate::dynamic::DynamicConfig {
                        registry,
                        devices: self.devices.clone(),
                        anonymous: cfg.dynamic_tags_anonymous,
                        gate: self.dynamic_gate.clone(),
                        status: self.status.clone(),
                    }
                }),
                self.client_rates.clone(),
                writes.cloned(),
            ))
            .token(token);
        if writes.is_some() {
            // The stack takes the longer one of its own limit (5 minutes) and the time that the client gives a request. With none of its
            // own it is the client's: a write that nobody waits for any more must not go to a PLC (RFC 0002 section 10).
            b = b.max_timeout_ms(0);
        }
        {
            // every limit is the configured one: the stack's own defaults (20 sessions, 10 subscriptions) are
            // not what a SCADA site configured (D-395)
            let usz = |v: i64| usize::try_from(v).unwrap_or(usize::MAX);
            let l = b.limits_mut();
            // The stack decodes a request into at most 1000 array elements and 5 chunks of 64 KiB, which refuses
            // a Read of 5000 nodes, a CreateMonitoredItems of 2000 items or a TranslateBrowsePaths on 100k nodes
            // with BadDecodingError although its own per-call limits allow them (found by the 3000-item test, D-397)
            l.max_array_length = MAX_ARRAY_LENGTH;
            l.max_message_size = MAX_MESSAGE_SIZE;
            l.max_chunk_count = MAX_MESSAGE_SIZE / 65_535 + 1;
            l.operational.max_nodes_per_translate_browse_paths_to_node_ids = MAX_ARRAY_LENGTH;
            l.subscriptions.max_subscriptions_per_session = usz(cfg.max_subscriptions_per_session);
            l.subscriptions.min_publishing_interval_ms = cfg.min_publishing_interval_ms.max(0) as f64;
            l.subscriptions.min_sampling_interval_ms = cfg.min_sampling_interval_ms.max(0) as f64;
            l.subscriptions.max_monitored_items_per_sub = usz(cfg.max_monitored_items_per_subscription);
            l.subscriptions.max_monitored_item_queue_size = usz(cfg.max_queue_size);
            l.subscriptions.max_notifications_per_publish =
                u64::try_from(cfg.max_notifications_per_publish).unwrap_or(0);
            l.subscriptions.max_queued_notifications = usz(cfg.max_queued_notifications);
            l.operational.max_references_per_browse_node = usz(cfg.max_references_per_browse);
        }
        // async-opcua defaults to `pki/` in the working directory, which would litter wherever the engine
        // was started: without a configured pki_dir the trust store lives in the temporary directory.
        let pki = crate::trust::pki_root(cfg);
        if let Some(dir) = cfg.trusted_certs_dir.as_deref().filter(|d| !d.is_empty()) {
            let n = crate::trust::mirror_trusted(std::path::Path::new(dir), &pki);
            info!(dir, changed = n, "opcua_server.trusted_certs_dir");
        }
        crate::trust::normalize_trusted(&pki);
        b = b.pki_dir(pki);
        if let (Some(cert), Some(key)) = (&cfg.certificate, &cfg.private_key) {
            b = b.certificate_path(cert.clone()).private_key_path(key.clone());
        } else if cfg.security_policies.iter().any(|p| p != "None") {
            b = b.create_sample_keypair(true);
        }
        // fail closed: a client certificate is accepted only when it sits in the trusted store
        b = b.trust_client_certs(false).check_cert_time(true);
        let mut tokens = std::collections::BTreeMap::new();
        for (i, (user, pass)) in self.users.iter().enumerate() {
            let t = ServerUserToken::user_pass(user.clone(), pass.clone());
            tokens.insert(format!("user{i}"), t.clone());
            b = b.add_user_token(format!("user{i}"), t);
        }
        for (i, file) in x509.iter().enumerate() {
            let name = x509_name(file);
            let mut t = ServerUserToken::x509(name, file);
            t.read_thumbprint();
            if t.thumbprint.is_none() {
                warn!(file = %file.display(), "opcua_server.x509_user_unreadable");
                continue;
            }
            tokens.insert(format!("x509_{i}"), t.clone());
            b = b.add_user_token(format!("x509_{i}"), t);
        }
        if cfg.x509_users {
            info!(users = tokens.keys().filter(|k| k.starts_with("x509_")).count(), "opcua_server.x509_users");
        }
        b = b.with_authenticator(std::sync::Arc::new(Authenticator::new(tokens, self.status.clone(), writes.cloned())));
        for name in &cfg.security_policies {
            let (policy, mode) = policy_of(name).ok_or_else(|| format!("unknown security policy {name}"))?;
            let ids = self.token_ids(mode != MessageSecurityMode::None, x509);
            b = b.add_endpoint(name.clone(), ServerEndpoint::new(path.clone(), policy, mode, &ids));
        }
        b.build()
    }
}

/// The name of an X.509 user: the one of the file of their certificate.
fn x509_name(file: &std::path::Path) -> &str {
    file.file_stem().and_then(|n| n.to_str()).unwrap_or("x509")
}

/// The variables of the tags that are read as often as the clients ask (`scan_mode: client`).
fn following(
    devices: &[Device],
    vars: &HashMap<String, HashMap<String, Var>>,
) -> HashMap<NodeId, crate::client_rates::Watched> {
    let mut out = HashMap::new();
    for device in devices {
        let Some(vars) = vars.get(&device.id).filter(|_| device.client_tags() > 0) else { continue };
        let id: std::sync::Arc<str> = device.id.as_str().into();
        for tag in device.tags.iter().filter(|t| device.follows_clients(t)) {
            if let Some(var) = vars.get(&tag.name) {
                out.insert(var.node.clone(), (id.clone(), tag.name.as_str().into()));
            }
        }
    }
    out
}

fn add_device(
    nm: &TagNodeManager,
    ns: u16,
    plan: &DevicePlan,
    channel: &str,
    dev: &Device,
    channels: &mut std::collections::HashSet<String>,
    events: bool,
) -> HashMap<String, Var> {
    add_device_nodes(&mut nm.address_space().write(), ns, plan, channel, dev, channels, events)
}

/// Gives the variables of the tags that clients can write `CurrentWrite`.
fn let_write(nm: &TagNodeManager, dev: &Device, vars: &HashMap<String, Var>, writes: &ClientWrites) {
    let mut space = nm.address_space().write();
    // the user's own level is what `ClientWrites::level` leaves of it
    let level = AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE;
    for var in dev.tags.iter().filter(|tag| writes.is_writable(dev, tag)).filter_map(|tag| vars.get(&tag.name)) {
        if let Some(NodeType::Variable(v)) = space.find_mut(&var.node) {
            v.set_access_level(level);
            v.set_user_access_level(level);
        }
    }
}

/// The nodes of one device in `sp`: its channel folder (once), the device folder, the tag group folders and a variable per
/// tag with its properties.
pub(crate) fn add_device_nodes(
    sp: &mut opcua::server::address_space::AddressSpace,
    ns: u16,
    plan: &DevicePlan,
    channel: &str,
    dev: &Device,
    channels: &mut std::collections::HashSet<String>,
    events: bool,
) -> HashMap<String, Var> {
    let mut vars = HashMap::new();
    let objects = NodeId::from(ObjectId::ObjectsFolder);
    if channels.insert(channel.to_string()) {
        sp.add_folder(&NodeId::new(ns, channel.to_string()), QualifiedName::new(ns, channel), channel, &objects);
    }
    let dev_node = NodeId::new(ns, plan.base.clone());
    // a device folder is the notifier of its tags' alarm events when alarms are served: a client may subscribe to events on it
    let mut folder = opcua::server::address_space::ObjectBuilder::new(
        &dev_node,
        QualifiedName::new(ns, dev.name.as_str()),
        dev.name.as_str(),
    )
    .is_folder()
    .organized_by(NodeId::new(ns, channel.to_string()));
    if events {
        folder = folder.event_notifier(opcua::nodes::EventNotifier::SUBSCRIBE_TO_EVENTS);
    }
    folder.insert(sp);
    for f in &plan.folders {
        let (id, parent) = (NodeId::new(ns, f.path.clone()), NodeId::new(ns, f.parent.clone()));
        match &f.description {
            // TAG-15: the folder of a described tag group carries the description (what `add_folder` builds, plus it)
            Some(d) => {
                opcua::server::address_space::ObjectBuilder::new(
                    &id,
                    QualifiedName::new(ns, f.name.as_str()),
                    f.name.as_str(),
                )
                .is_folder()
                .description(d.as_str())
                .organized_by(parent)
                .insert(sp);
            }
            None => {
                sp.add_folder(&id, QualifiedName::new(ns, f.name.as_str()), f.name.as_str(), &parent);
            }
        }
    }
    for v in &plan.vars {
        let id = NodeId::new(ns, v.path.clone());
        let mut b = VariableBuilder::new(&id, QualifiedName::new(ns, v.name.as_str()), v.name.as_str())
            .data_type(v.data_type)
            .value(default_variant(v.data_type))
            .access_level(AccessLevel::CURRENT_READ)
            .user_access_level(AccessLevel::CURRENT_READ)
            .historizing(false)
            .minimum_sampling_interval(0.0)
            .component_of(NodeId::new(ns, v.parent.clone()));
        if let Some(d) = &v.description {
            b = b.description(d.as_str());
        }
        if v.analog {
            b = b.has_type_definition(opcua::types::VariableTypeId::AnalogItemType);
        }
        if let Some(dims) = &v.dims {
            // an array tag (D-471): ValueRank is the number of dimensions, ArrayDimensions their lengths
            b = b.value_rank(dims.len() as i32).array_dimensions(dims).value(default_array(v.data_type, dims));
        }
        b.insert(sp);
        add_properties(sp, ns, &id, v);
        vars.insert(v.tag.clone(), Var { node: id, data_type: v.data_type, dims: v.dims.clone() });
    }
    vars
}

/// The standard properties of an analog item (OPC 10000-8): `EURange` and `EngineeringUnits`, read-only
/// `PropertyType` variables that clients browse under the tag (`HasProperty`) and read by name; a percent deadband
/// reads the range from here (IF-09).
fn add_properties(sp: &mut opcua::server::address_space::AddressSpace, ns: u16, parent: &NodeId, v: &VarPlan) {
    let mut property = |name: &str, data_type: DataTypeId, value: Variant| {
        let id = NodeId::new(ns, format!("{}.{name}", v.path));
        VariableBuilder::new(&id, QualifiedName::new(0, name), name)
            .data_type(data_type)
            .value(value)
            .value_rank(-1)
            .access_level(AccessLevel::CURRENT_READ)
            .user_access_level(AccessLevel::CURRENT_READ)
            .has_type_definition(VariableTypeId::PropertyType)
            .property_of(parent.clone())
            .insert(sp);
    };
    if let Some((low, high)) = v.eu_range {
        property("EURange", DataTypeId::Range, Variant::from(ExtensionObject::from_message(Range { low, high })));
    }
    if let Some(unit) = &v.units {
        let info = EUInformation {
            namespace_uri: UAString::from("http://www.opcfoundation.org/UA/units/un/cefact"),
            unit_id: unece_unit_id(unit),
            display_name: LocalizedText::new("", unit),
            description: LocalizedText::new("", ""),
        };
        property("EngineeringUnits", DataTypeId::EUInformation, Variant::from(ExtensionObject::from_message(info)));
    }
}

#[async_trait]
impl NorthPlugin for OpcUaNorth {
    fn kind(&self) -> &'static str {
        "opcua"
    }

    async fn run(self: Box<Self>, mut ctx: NorthContext) -> Result<(), NorthError> {
        let status = self.status.clone();
        let result = self.serve(&mut ctx, &status).await;
        status.set_running(false);
        if let Some(registry) = &self.dynamic {
            // the sessions that held the dynamic tags are gone with the server
            registry.clear();
        }
        if let Some(rates) = &self.client_rates {
            rates.close();
        }
        if let Err(e) = &result {
            status.set_error(e.to_string());
        }
        result
    }
}

impl OpcUaNorth {
    async fn serve(&self, ctx: &mut NorthContext, status: &OpcUaStatus) -> Result<(), NorthError> {
        let token = ctx.shutdown.child_token();
        // read once: the id of a user is their place in this list, and somebody can add a file at any moment
        let x509 = self.x509_files();
        let writes = self.client_writes(&token, &x509);
        let (server, handle) = self.build(token.clone(), writes.as_ref(), &x509).map_err(NorthError::Config)?;
        let tags = handle
            .node_managers()
            .get_of_type::<IndexedTags>()
            .ok_or_else(|| NorthError::Other("opcua: the tag node manager is missing".into()))?;
        let nm = tags.tags().clone();
        let ns = handle
            .get_namespace_index(&self.cfg.namespace_uri)
            .ok_or_else(|| NorthError::Other("opcua: the tag namespace was not registered".into()))?;
        if self.cfg.kepserverex_namespace_index && ns != 2 {
            return Err(NorthError::Config(format!(
                "opcua_server: the tag namespace is ns={ns}, not ns=2 as in KEPServerEX (namespace_uri {:?} is also a \
                 namespace of the server itself); change namespace_uri or set kepserverex_namespace_index: false",
                self.cfg.namespace_uri
            )));
        }
        info!(namespace = ns, endpoint = %self.cfg.endpoint, "opcua: address space");
        // dynamic tags (TAG-13): none from an earlier server stay, and the nodes learn where their values are
        let dyn_nodes = tags.dynamic().cloned();
        if let Some(d) = &dyn_nodes {
            if let Some(registry) = &self.dynamic {
                registry.clear();
            }
            d.bind(ns, ctx.store.clone());
        }

        // device id -> tag -> variable
        let mut map: HashMap<String, HashMap<String, Var>> = HashMap::new();
        let mut channels = std::collections::HashSet::new();
        let mut sources = Sources::default();
        let mut paths: Vec<String> = Vec::new();
        for dev in self.devices.iter() {
            let plan = plan_device(dev);
            for (tag, why) in &plan.skipped {
                warn!(device = %dev.id, tag = %tag, error = %why, "opcua_server.tag_skipped");
            }
            let vars = add_device(&nm, ns, &plan, &dev.channel, dev, &mut channels, self.alarms.is_some());
            if let Some(writes) = &writes {
                let_write(&nm, dev, &vars, writes);
            }
            map.insert(dev.id.clone(), vars);
            paths.push(plan.base.clone());
            sources.folders.insert(dev.id.clone(), plan.base.clone());
        }
        if let Some(writes) = &writes {
            let node = |device: &str, tag: &str| {
                map.get(device).and_then(|vars| vars.get(tag)).map(|var| (var.node.clone(), var.data_type))
            };
            writes.bind(node, paths.iter().enumerate().map(|(i, path)| (i, path.as_str())));
        }
        sources.namespace = ns;
        self.conditions.set_sources(sources);
        // the tree is built: what the path index may hold of it (nothing yet, nobody is connected) is forgotten all the same
        tags.invalidate();

        if let Some(rates) = &self.client_rates {
            rates.bind(following(&self.devices, &map));
        }

        let given = lock(&self.listener).take();
        status.set_running(true);
        let mut server_task = tokio::spawn(async move {
            match given {
                Some(listener) => server.run_with(listener).await,
                None => server.run().await,
            }
        });
        // the array variables and their shape (D-471)
        let shapes: HashMap<NodeId, Vec<u32>> = map
            .values()
            .flat_map(|vars| vars.values())
            .filter_map(|v| Some((v.node.clone(), v.dims.clone()?)))
            .collect();
        let update = Duration::from_millis(u64::try_from(self.cfg.update_ms).unwrap_or(250).max(10));
        let subs = handle.subscriptions().clone();
        let mut pending: HashMap<NodeId, (DataTypeId, TagValue)> = HashMap::new();
        // the dynamic nodes' values: their shape is the node's own (a dynamic tag comes and goes)
        let mut pending_dyn: HashMap<NodeId, (DataTypeId, Option<Vec<u32>>, TagValue)> = HashMap::new();
        let flush = |pending: &mut HashMap<NodeId, (DataTypeId, TagValue)>,
                     pending_dyn: &mut HashMap<NodeId, (DataTypeId, Option<Vec<u32>>, TagValue)>| {
            if pending.is_empty() && pending_dyn.is_empty() {
                return;
            }
            let mut batch: Vec<(NodeId, opcua::types::DataValue)> = pending
                .drain()
                .map(|(id, (t, tv))| {
                    let dv = shaped_value(t, shapes.get(&id).map(Vec::as_slice), &tv);
                    (id, dv)
                })
                .collect();
            batch.extend(pending_dyn.drain().map(|(id, (t, dims, tv))| (id, shaped_value(t, dims.as_deref(), &tv))));
            crate::manager::set_values(&nm, &subs, batch);
        };
        let load = |pending: &mut HashMap<NodeId, (DataTypeId, TagValue)>,
                    device: &str,
                    store: &opentag_core::store::TagStoreReader| {
            if let Some(vars) = map.get(device) {
                let snap = store.snapshot(device);
                for (name, tv) in snap.iter() {
                    if let Some(v) = vars.get(name) {
                        pending.insert(v.node.clone(), (v.data_type, tv.clone()));
                    }
                }
            }
        };
        // a tag that has no value yet is Bad (waiting for initial data), never a good zero: on a standby node of a
        // pair, which polls nothing, every tag stays so until the node becomes the active one
        for vars in map.values() {
            for v in vars.values() {
                pending.insert(
                    v.node.clone(),
                    (v.data_type, TagValue::new(None, opentag_core::value::Quality::Stale, None)),
                );
            }
        }
        for dev in self.devices.iter() {
            load(&mut pending, &dev.id, &ctx.store);
        }
        flush(&mut pending, &mut pending_dyn);

        // the alarms: the retained conditions start as they stand, and every row the alarm service commits after this point
        // is an event (a follower is taken before the state is read, so nothing falls in between)
        let mut rows = self.alarms.as_ref().map(|a| a.subscribe());
        if let Some(a) = &self.alarms {
            self.conditions.load(&a.standing());
        }
        let mut reconcile_tick = tokio::time::interval(Duration::from_secs(2));

        let pki = crate::trust::pki_root(&self.cfg);
        let rejected_dir = Some(pki.join("rejected"));
        let trusted_src = self.cfg.trusted_certs_dir.clone().filter(|d| !d.is_empty());
        let info = handle.info().clone();
        let mut prune_tick = tokio::time::interval(Duration::from_secs(30));
        let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
        let mut mirror_tick = tokio::time::interval(Duration::from_secs(5));
        let mut tick = tokio::time::interval(update);
        let mut dyn_tick = tokio::time::interval(Duration::from_secs(1));
        let mut shown_level = self.service_level.load(std::sync::atomic::Ordering::Relaxed);
        handle.set_service_level(shown_level);
        loop {
            // when the next monitored item is due for its second look (D-490)
            let look = async {
                match crate::manager::next_look(&nm) {
                    Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                    None => std::future::pending().await,
                }
            };
            // the next row of the alarm service, `None` once it has gone or when there are no alarms
            let row = async {
                match rows.as_mut() {
                    Some(r) => Some(r.recv().await),
                    None => std::future::pending().await,
                }
            };
            let mut rows_closed = false;
            tokio::select! {
                _ = ctx.shutdown.cancelled() => break,
                _ = look => crate::manager::resample_held(&nm, &subs),
                Some(got) = row => match got {
                    Ok(r) => {
                        if let Some(e) = self.conditions.follow(&r) {
                            conditions::emit(&subs, std::slice::from_ref(&e));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        warn!(missed, "opcua_server.alarm_rows_lagged");
                        if let Some(a) = &self.alarms {
                            conditions::emit(&subs, &self.conditions.reconcile(&a.standing()));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => rows_closed = true,
                },
                _ = reconcile_tick.tick() => {
                    // what the stream cannot show: a state copied in on a standby node, a row that was missed
                    if let Some(a) = &self.alarms {
                        conditions::emit(&subs, &self.conditions.reconcile(&a.standing()));
                    }
                }
                // the server ends only on shutdown; if it ends before, say why (a port already in use
                // was only visible as a log line, and the plugin went on as if it served)
                ended = &mut server_task => {
                    token.cancel();
                    // the shutdown token ends the server too, and both can be ready when this loop looks: the server
                    // ending because it was told to is a clean stop, not a failure (it was reported as one, and
                    // logged by the runtime, whenever the loop was busy at that moment)
                    if ctx.shutdown.is_cancelled() {
                        return Ok(());
                    }
                    return Err(NorthError::Other(match ended {
                        Ok(Ok(())) => "opcua: the server stopped on its own".to_string(),
                        Ok(Err(e)) => format!("opcua: the server stopped: {e}"),
                        Err(e) => format!("opcua: the server task failed: {e}"),
                    }));
                }
                _ = tick.tick() => flush(&mut pending, &mut pending_dyn),
                _ = dyn_tick.tick(), if dyn_nodes.is_some() => {
                    if let Some(d) = &dyn_nodes {
                        // tags nobody holds go; a value that arrived before its node was there reaches it now
                        d.sweep(&nm);
                        d.reload(false, &mut pending_dyn);
                    }
                }
                _ = stats_tick.tick() => {
                    // the owner may have changed the service level (a standby becomes the active node)
                    let level = self.service_level.load(std::sync::atomic::Ordering::Relaxed);
                    if level != shown_level {
                        handle.set_service_level(level);
                        shown_level = level;
                        info!(service_level = level, "opcua_server.service_level");
                    }
                    let n = |id: VariableId| match info.diagnostics.get(id).and_then(|d| d.value) {
                        Some(Variant::UInt32(n)) => n,
                        _ => 0,
                    };
                    status.set_sessions(
                        n(VariableId::Server_ServerDiagnostics_ServerDiagnosticsSummary_CurrentSessionCount),
                        n(VariableId::Server_ServerDiagnostics_ServerDiagnosticsSummary_CurrentSubscriptionCount),
                    );
                    // a client that went away without a word: its items, and what they hold, go here
                    let sessions = n(VariableId::Server_ServerDiagnostics_ServerDiagnosticsSummary_CumulatedSessionCount);
                    let lost = nm.inner().forget_lost(&subs, sessions);
                    if let Some(d) = &dyn_nodes {
                        d.items_removed(lost);
                    }
                    status.set_rejected(
                        n(VariableId::Server_ServerDiagnostics_ServerDiagnosticsSummary_RejectedRequestsCount),
                        n(VariableId::Server_ServerDiagnostics_ServerDiagnosticsSummary_SecurityRejectedRequestsCount),
                    );
                }
                _ = mirror_tick.tick() => {
                    let n = crate::trust::normalize_trusted(&pki);
                    if n > 0 {
                        info!(renamed = n, "opcua_server.trusted_certificates_renamed");
                    }
                    if let Some(src) = &trusted_src {
                        let n = crate::trust::mirror_trusted(std::path::Path::new(src), &pki);
                        if n > 0 {
                            info!(changed = n, "opcua_server.trusted_certs_dir_synced");
                        }
                    }
                }
                _ = prune_tick.tick() => {
                    if let Some(dir) = &rejected_dir {
                        let n = crate::pki::prune_rejected(dir, crate::pki::MAX_REJECTED);
                        if n > 0 {
                            warn!(removed = n, keep = crate::pki::MAX_REJECTED, "opcua_server.rejected_certificates_pruned");
                        }
                    }
                }
                change = ctx.events.recv() => match change {
                    None => break,
                    Some(Change::Batch(b)) => {
                        if let Some(device) = crate::dynamic::DynamicNodes::slot_device(b.device_name()) {
                            if let Some(d) = &dyn_nodes {
                                d.nodes_of(device, b.iter(), &mut pending_dyn);
                            }
                        } else if let Some(vars) = map.get(b.device_name()) {
                            for (name, tv) in b.iter() {
                                if let Some(v) = vars.get(name) {
                                    pending.insert(v.node.clone(), (v.data_type, tv.clone()));
                                }
                            }
                        }
                    }
                    Some(Change::Lagged(_)) => {
                        for dev in self.devices.iter() {
                            load(&mut pending, &dev.id, &ctx.store);
                        }
                        if let Some(d) = &dyn_nodes {
                            d.reload(true, &mut pending_dyn);
                        }
                    }
                },
            }
            if rows_closed {
                // the alarm service is gone; what stands stays as it was
                rows = None;
            }
        }
        token.cancel();
        let _ = server_task.await;
        Ok(())
    }
}
