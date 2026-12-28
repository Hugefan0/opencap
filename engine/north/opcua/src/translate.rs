//! `TranslateBrowsePathsToNodeIds` with an index of the children of a big folder (D-600).
//!
//! The stack's in-memory node manager resolves one element of a browse path by walking **every** forward reference of the
//! node and comparing the browse name of each target (`find_references`, then `find_node`, then a name comparison). In a
//! folder of 100,000 tags that is 60 to 68 ms for each path element of each path, so a SCADA that resolves its tag list by
//! path (Ignition, WinCC) waited 13 s for 200 paths at connect time (D-580). The stack gives `InMemoryNodeManagerImpl` no
//! hook for the service, so the tag node manager is wrapped by [`IndexedTags`], which answers `TranslateBrowsePaths`
//! itself and passes every other service to the stack's node manager unchanged (the pattern `WithConditions` uses for the
//! core node manager, D-582). Being around every service, it is also where a protocol trace learns the nodes of a request
//! ([`crate::trace`], D-783).
//!
//! **The answer is the stack's answer.** [`step`] is the stack's per-element loop, rewritten over owned values, with one
//! change: for a forward element with a browse name, from a node that has [`MIN_INDEXED`] or more forward references, the
//! walk is replaced by a lookup in [`Children`], the node's references grouped by the hash of the target's browse name:
//!
//! - the same candidates are looked at: every forward reference of the node, whatever its type, with the same test of the
//!   element's `ReferenceTypeId` and `IncludeSubtypes` (`type_tree.is_subtype_of`, or equality) and the same duplicate
//!   rule (a node found twice is one target);
//! - a candidate is **verified** against the node itself (it exists in the address space and its browse name equals the
//!   name asked for), so two names with the same hash are never confused and a stale entry cannot answer;
//! - a reference to a node this manager does not hold, in a namespace it does not own (a `HasTypeDefinition` to
//!   `FolderType`), is an external reference, which the stack hands to the node manager that owns it with the browse name
//!   still to be matched; the index keeps those apart and returns the ones the element's reference type admits, so the
//!   core node manager is asked as it was before;
//! - everything else is the stack's walk, untouched: a null browse name (any child), an inverse element (`..`), and a node
//!   with few references.
//!
//! `tests/translate.rs` runs both over the same paths on a live server and compares every status code and target; the unit
//! tests below compare [`step`] with and without the index on a space that has every shape the server builds.
//!
//! **Kept current.** The index of a folder is built the first time a path goes through it, from the address space at that
//! moment, and kept in a table; [`IndexedTags::invalidate`] empties the table, and it is called after every change of the
//! tree (the devices are added before the server runs, and the services that would change the tree, which the stack refuses
//! for this node manager, empty it too). A build that raced with a change is used for its own request and not kept.

use opcua::server::node_manager::memory::InMemoryNodeManagerImpl;
use opcua::types::Variant;

use crate::trace::{self, Capture, Detail, NodeNote};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use opcua::nodes::{DefaultTypeTree, TypeTree};
use opcua::server::address_space::AddressSpace;
use opcua::server::diagnostics::NamespaceMetadata;
use opcua::server::node_manager::{
    AddNodeItem, AddReferenceItem, BrowseNode, BrowsePathItem, DeleteNodeItem, DeleteReferenceItem, DynNodeManager,
    ExternalReferenceRequest, HistoryNode, HistoryUpdateNode, MethodCall, MonitoredItemRef, MonitoredItemUpdateRef,
    NodeManager, NodeManagerBuilder, QueryRequest, ReadNode, RegisterNodeItem, RequestContext, ServerContext,
    WriteNode,
};
use opcua::server::CreateMonitoredItem;
use opcua::types::{
    AttributeId, BrowseDirection, ExpandedNodeId, MonitoringMode, NodeId, QualifiedName, ReadAnnotationDataDetails,
    ReadAtTimeDetails, ReadEventDetails, ReadProcessedDetails, ReadRawModifiedDetails, RelativePathElement, StatusCode,
    TimestampsToReturn,
};

use crate::dynamic::{DynamicConfig, DynamicNodes, Held, Judged};
use crate::manager::TagNodeManager;
use opentag_core::sync::{rlock, wlock};

/// A node with fewer forward references than this is walked as the stack does: a scan of that many references costs about
/// as much as a lookup, and an index of every node would cost memory for nothing.
pub const MIN_INDEXED: usize = 32;

/// One forward reference of an indexed node.
struct Entry {
    /// index into [`Children::types`]
    reference_type: u32,
    target: NodeId,
}

/// The entries whose targets' browse names have one hash: one, almost always.
enum Slot {
    One(Entry),
    Many(Vec<Entry>),
}

impl Slot {
    fn entries(&self) -> &[Entry] {
        match self {
            Slot::One(e) => std::slice::from_ref(e),
            Slot::Many(v) => v,
        }
    }
}

/// The forward references of one node, grouped for lookup by the target's browse name.
pub struct Children {
    /// the distinct reference types of the node's references
    types: Vec<NodeId>,
    /// hash of the target's browse name -> the references to targets of that hash held in this address space
    by_name: HashMap<u64, Slot>,
    /// the references to nodes this manager does not hold, in a namespace it does not own
    foreign: Vec<Entry>,
}

/// The key of a browse name in [`Children::by_name`]. The hashes are of the node's own children (configuration), never of
/// what a client sends; a client's name is hashed only to look it up, and the candidate is verified.
fn name_key(name: &QualifiedName) -> u64 {
    let mut h = DefaultHasher::new();
    name.hash(&mut h);
    h.finish()
}

impl Children {
    fn build(space: &AddressSpace, tree: &dyn TypeTree, node: &NodeId) -> Self {
        let mut types: Vec<NodeId> = Vec::new();
        let mut by_name: HashMap<u64, Slot> = HashMap::new();
        let mut foreign = Vec::new();
        for rf in space.find_references(node, None::<(NodeId, bool)>, tree, BrowseDirection::Forward) {
            let reference_type = match types.iter().position(|t| t == rf.reference_type) {
                Some(i) => i,
                None => {
                    types.push(rf.reference_type.clone());
                    types.len() - 1
                }
            } as u32;
            let entry = Entry { reference_type, target: rf.target_node.clone() };
            match space.find_node(rf.target_node) {
                Some(target) => {
                    let key = name_key(target.as_node().browse_name());
                    match by_name.remove(&key) {
                        None => {
                            by_name.insert(key, Slot::One(entry));
                        }
                        Some(Slot::One(first)) => {
                            by_name.insert(key, Slot::Many(vec![first, entry]));
                        }
                        Some(Slot::Many(mut all)) => {
                            all.push(entry);
                            by_name.insert(key, Slot::Many(all));
                        }
                    }
                }
                None if !space.namespaces().contains_key(&rf.target_node.namespace) => foreign.push(entry),
                None => {} // a reference to a node of this namespace that does not exist: the stack skips it too
            }
        }
        Self { types, by_name, foreign }
    }

    fn candidates(&self, name: &QualifiedName) -> &[Entry] {
        self.by_name.get(&name_key(name)).map_or(&[], Slot::entries)
    }
}

/// Does a reference of type `reference_type` pass the element's `ReferenceTypeId` and `IncludeSubtypes`? (A null type
/// admits every reference.) The test of the stack's reference iterator.
fn admits(filter: &Option<(NodeId, bool)>, tree: &dyn TypeTree, reference_type: &NodeId) -> bool {
    match filter {
        None => true,
        Some((wanted, true)) => tree.is_subtype_of(reference_type, wanted),
        Some((wanted, false)) => reference_type == wanted,
    }
}

/// The indexes of the big folders of one address space.
#[derive(Default)]
pub struct ChildIndex {
    folders: RwLock<HashMap<NodeId, Arc<Children>>>,
    /// bumped by every [`invalidate`](Self::invalidate); an index built before it is not kept
    generation: AtomicU64,
}

impl ChildIndex {
    /// Forget every index: the tree changed.
    pub fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        wlock(&self.folders).clear();
    }

    /// The index of `node`, built now if the node has [`MIN_INDEXED`] or more forward references and none is kept;
    /// `None` for a node that has fewer (it is walked).
    fn of(&self, space: &AddressSpace, tree: &dyn TypeTree, node: &NodeId) -> Option<Arc<Children>> {
        if let Some(c) = rlock(&self.folders).get(node) {
            return Some(c.clone());
        }
        // a node with fewer references than MIN_INDEXED is walked (the iterator is lazy: this looks at MIN_INDEXED at most)
        space.find_references(node, None::<(NodeId, bool)>, tree, BrowseDirection::Forward).nth(MIN_INDEXED - 1)?;
        let generation = self.generation.load(Ordering::Acquire);
        let built = Arc::new(Children::build(space, tree, node));
        let mut kept = wlock(&self.folders);
        if self.generation.load(Ordering::Acquire) == generation {
            kept.insert(node.clone(), built.clone());
        }
        Some(built)
    }

    /// `(folders indexed, references in them)`.
    #[cfg(test)]
    fn size(&self) -> (usize, usize) {
        let kept = rlock(&self.folders);
        let references = |c: &Children| c.foreign.len() + c.by_name.values().map(|s| s.entries().len()).sum::<usize>();
        (kept.len(), kept.values().map(|c| references(c)).sum())
    }
}

/// What one element of a path found from one node: a target, the depth it was found at and, for an external reference, the
/// browse name its owner still has to match.
type Hit = (NodeId, Option<QualifiedName>);

/// The nodes one path element leads to from `from`: the stack's loop over the node's references, or a lookup in `index`
/// where there is one (`None`: the stack's way, which is also how the answer is checked in the tests).
///
/// `found` collects the matched targets, `seen` is the set of nodes matched at this depth (a node reached twice is one
/// target); the external references are returned in the hits.
fn step(
    space: &AddressSpace,
    tree: &dyn TypeTree,
    index: Option<&ChildIndex>,
    from: &NodeId,
    element: &RelativePathElement,
    seen: &mut HashSet<NodeId>,
    hits: &mut Vec<Hit>,
) {
    let filter =
        (!element.reference_type_id.is_null()).then(|| (element.reference_type_id.clone(), element.include_subtypes));
    if let Some(index) = index.filter(|_| !element.is_inverse && !element.target_name.is_null()) {
        if let Some(children) = index.of(space, tree, from) {
            for e in children.candidates(&element.target_name) {
                if !admits(&filter, tree, &children.types[e.reference_type as usize]) || seen.contains(&e.target) {
                    continue;
                }
                // the node itself decides: a hash is not a name
                let named =
                    space.find_node(&e.target).is_some_and(|n| n.as_node().browse_name() == &element.target_name);
                if named {
                    seen.insert(e.target.clone());
                    hits.push((e.target.clone(), None));
                }
            }
            for e in &children.foreign {
                if admits(&filter, tree, &children.types[e.reference_type as usize]) {
                    hits.push((e.target.clone(), Some(element.target_name.clone())));
                }
            }
            return;
        }
    }
    let direction = if element.is_inverse { BrowseDirection::Inverse } else { BrowseDirection::Forward };
    for rf in space.find_references(from, filter, tree, direction) {
        if seen.contains(rf.target_node) {
            continue;
        }
        let Some(node) = space.find_node(rf.target_node) else {
            if !space.namespaces().contains_key(&rf.target_node.namespace) {
                hits.push((rf.target_node.clone(), Some(element.target_name.clone())));
            }
            continue;
        };
        if element.target_name.is_null() || node.as_node().browse_name() == &element.target_name {
            seen.insert(rf.target_node.clone());
            hits.push((rf.target_node.clone(), None));
        }
    }
}

/// The nodes a whole path leads to: every node matched at each depth with that depth, the stack's result for the item
/// (the services layer hands the shorter matches on to the other node managers and takes the full ones as the answer).
fn walk(
    space: &AddressSpace,
    tree: &dyn TypeTree,
    index: Option<&ChildIndex>,
    start: &NodeId,
    path: &[RelativePathElement],
) -> Vec<(NodeId, usize, Option<QualifiedName>)> {
    let mut matching: HashSet<NodeId> = HashSet::from([start.clone()]);
    let mut results = Vec::new();
    for (depth, element) in path.iter().enumerate() {
        let mut next: HashSet<NodeId> = HashSet::new();
        let mut hits = Vec::new();
        for from in matching.drain() {
            step(space, tree, index, &from, element, &mut next, &mut hits);
        }
        results.extend(hits.into_iter().map(|(node, unmatched)| (node, depth + 1, unmatched)));
        matching = next;
    }
    results
}

/// The stack's `translate_browse_paths` for one item (async-opcua 0.19, `node_manager/memory/mod.rs`).
fn translate_item(
    space: &AddressSpace,
    tree: &dyn TypeTree,
    index: &ChildIndex,
    node_manager_index: usize,
    item: &mut BrowsePathItem,
) {
    if let Some(name) = item.unmatched_browse_name() {
        let is_full_match =
            space.find_node(item.node_id()).is_some_and(|n| name.is_null() || n.as_node().browse_name() == name);
        if !is_full_match {
            return;
        }
        item.set_browse_name_matched(node_manager_index);
    }
    let path = item.path();
    let start = item.node_id().clone();
    for (node, depth, unmatched) in walk(space, tree, Some(index), &start, path) {
        item.add_element(node, depth, unmatched);
    }
}

/// The tag node manager with `TranslateBrowsePathsToNodeIds` answered from an index (see the module's comment). Every other
/// service is the stack's own.
pub struct IndexedTags {
    tags: Arc<TagNodeManager>,
    index: ChildIndex,
    /// `false`: the stack's own translation (for comparing the two)
    indexed: bool,
    /// Dynamic tags (TAG-13): `None` when no device has them, and every service is then the stack's own
    dynamic: Option<Arc<DynamicNodes>>,
}

impl IndexedTags {
    async fn create_items(
        &self,
        context: &RequestContext,
        items: &mut [&mut CreateMonitoredItem],
    ) -> Result<(), StatusCode> {
        let Some(dynamic) = &self.dynamic else { return self.tags.create_monitored_items(context, items).await };
        let mut refused: Vec<(usize, StatusCode)> = Vec::new();
        let mut held: Vec<(usize, Held)> = Vec::new();
        for (i, item) in items.iter().enumerate() {
            match dynamic.ensure(&self.tags, &context.token, context.session_id, &item.item_to_monitor().node_id) {
                Judged::NotDynamic => {}
                Judged::Refused(code) => refused.push((i, code)),
                Judged::Node(h) => held.push((i, h)),
            }
        }
        // a tag that has a value already starts the item with it; the others start at "waiting for initial data" and the
        // server's loop delivers the first value as a change
        for (_, h) in &held {
            dynamic.deliver(&self.tags, &context.subscriptions, h);
        }
        let done = self.tags.create_monitored_items(context, items).await;
        for (i, code) in refused {
            items[i].set_status(code);
        }
        let accepted: Vec<_> = held
            .into_iter()
            .filter(|(i, _)| items[*i].status_code().is_good())
            .map(|(i, h)| (items[i].handle(), h.node))
            .collect();
        dynamic.items_added(&accepted);
        done
    }

    async fn translate(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut BrowsePathItem<'_>],
    ) -> Result<(), StatusCode> {
        if !self.indexed {
            return self.tags.translate_browse_paths_to_node_ids(context, nodes).await;
        }
        let space = self.tags.address_space().read();
        let tree = context.type_tree.read();
        for item in nodes.iter_mut() {
            translate_item(&space, &*tree, &self.index, context.current_node_manager_index, item);
        }
        Ok(())
    }

    async fn read_tags(
        &self,
        context: &RequestContext,
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
        nodes_to_read: &mut [&mut ReadNode],
        values: Option<&mut Values>,
    ) -> Result<(), StatusCode> {
        let Some(dynamic) = &self.dynamic else {
            return self.read_stack(context, max_age, timestamps_to_return, nodes_to_read, values).await;
        };
        // dynamic tags: make the nodes the request names, wait for the first value of a Value read of a new one, then let the
        // stack read as it always does
        let mut refused: Vec<(usize, StatusCode)> = Vec::new();
        let mut waits: Vec<Held> = Vec::new();
        for (i, n) in nodes_to_read.iter().enumerate() {
            match dynamic.ensure(&self.tags, &context.token, context.session_id, &n.node().node_id) {
                Judged::NotDynamic => {}
                Judged::Refused(code) => refused.push((i, code)),
                Judged::Node(held) => {
                    if n.node().attribute_id == AttributeId::Value && !waits.contains(&held) {
                        waits.push(held);
                    }
                }
            }
        }
        // concurrently: the waits of one request overlap, they do not add up
        futures_util::future::join_all(waits.iter().map(|h| dynamic.wait_first(h))).await;
        for held in &waits {
            dynamic.deliver(&self.tags, &context.subscriptions, held);
        }
        let done = self.read_stack(context, max_age, timestamps_to_return, nodes_to_read, values).await;
        for (i, code) in refused {
            nodes_to_read[i].set_error(code);
        }
        done
    }

    /// The read of the stack. For a trace that records values it is made in the two steps the stack makes it in, since
    /// the value of a [`ReadNode`] cannot be read back from it (D-783).
    async fn read_stack(
        &self,
        context: &RequestContext,
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
        nodes_to_read: &mut [&mut ReadNode],
        values: Option<&mut Values>,
    ) -> Result<(), StatusCode> {
        let Some(values) = values else {
            return self.tags.read(context, max_age, timestamps_to_return, nodes_to_read).await;
        };
        let (mut of_values, mut others) = (Vec::new(), Vec::new());
        for (i, node) in nodes_to_read.iter_mut().enumerate() {
            if node.node().attribute_id == AttributeId::Value {
                of_values.push((i, &mut **node));
            } else {
                others.push(&mut **node);
            }
        }
        if !others.is_empty() {
            self.tags.read(context, max_age, timestamps_to_return, &mut others).await?;
        }
        if !of_values.is_empty() {
            let ids: Vec<_> = of_values.iter().map(|(_, node)| node.node()).collect();
            let space = self.tags.address_space();
            let read = self.tags.inner().read_values(context, space, &ids, max_age, timestamps_to_return).await;
            for ((i, node), value) in of_values.into_iter().zip(read) {
                values.keep(i, value.value.as_ref());
                node.set_result(value);
            }
        }
        Ok(())
    }

    fn new(tags: Arc<TagNodeManager>, indexed: bool, dynamic: Option<Arc<DynamicNodes>>) -> Self {
        Self { tags, index: ChildIndex::default(), indexed, dynamic }
    }

    /// The dynamic nodes of this server (`None`: no device has dynamic tags).
    pub fn dynamic(&self) -> Option<&Arc<DynamicNodes>> {
        self.dynamic.as_ref()
    }

    /// The tag node manager of the stack that this one wraps.
    pub fn tags(&self) -> &Arc<TagNodeManager> {
        &self.tags
    }

    /// Call after the tree of the address space changed (nodes or references added or removed).
    pub fn invalidate(&self) {
        self.index.invalidate();
    }
}

/// The builder of [`IndexedTags`]: it builds the tag node manager with `inner` and wraps it.
pub struct IndexedTagsBuilder {
    pub inner: Box<dyn NodeManagerBuilder>,
    /// `false`: leave the translation to the stack
    pub indexed: bool,
    /// Dynamic tags (TAG-13, D-650): given when at least one device has them on
    pub dynamic: Option<DynamicConfig>,
}

impl NodeManagerBuilder for IndexedTagsBuilder {
    fn build(self: Box<Self>, context: ServerContext) -> Arc<DynNodeManager> {
        let built = self.inner.build(context);
        let tags = built
            .into_any_arc()
            .downcast::<TagNodeManager>()
            .unwrap_or_else(|_| unreachable!("the tag node manager builder builds a TagNodeManager"));
        Arc::new(IndexedTags::new(tags, self.indexed, self.dynamic.map(DynamicNodes::new)))
    }
}

/// The first values of a Read, as text, for a trace that records them.
struct Values(Vec<Option<String>>);

impl Values {
    fn new(first: usize) -> Self {
        Self(vec![None; first])
    }

    fn keep(&mut self, index: usize, value: Option<&Variant>) {
        if let Some(slot) = self.0.get_mut(index) {
            *slot = value.map(trace::text);
        }
    }

    fn take(&mut self, index: usize) -> Option<String> {
        self.0.get_mut(index).and_then(Option::take)
    }
}

fn plain(node: &NodeId, status: Option<StatusCode>) -> NodeNote {
    NodeNote { node: trace::shown(node), status: status.map(trace::shown), value: None }
}

/// Hands the nodes of one call to the trace: the first of them, and how many there were.
fn note(
    context: &RequestContext,
    capture: Capture,
    services: &[&str],
    count: usize,
    nodes: impl Iterator<Item = NodeNote>,
) {
    let detail = Detail { user: trace::shown(&context.token.0), count, nodes: nodes.take(capture.max_nodes).collect() };
    trace::global().nodes(context.session_id, services, detail);
}

#[async_trait]
impl NodeManager for IndexedTags {
    fn owns_node(&self, id: &NodeId) -> bool {
        self.tags.owns_node(id)
    }

    fn name(&self) -> &str {
        NodeManager::name(&*self.tags)
    }

    fn owns_server_events(&self) -> bool {
        self.tags.owns_server_events()
    }

    fn handle_new_node(&self, parent_id: &ExpandedNodeId) -> bool {
        self.tags.handle_new_node(parent_id)
    }

    fn namespaces_for_user(&self, context: &RequestContext) -> Vec<NamespaceMetadata> {
        // the stack asks this while a session is activated: the only place that says which session that is (D-783)
        if trace::global().active() {
            tracing::debug!(target: trace::TARGET, session = context.session_id, "opcua_trace.session");
        }
        self.tags.namespaces_for_user(context)
    }

    async fn init(&self, type_tree: &mut DefaultTypeTree, context: ServerContext) {
        self.tags.init(type_tree, context).await;
    }

    async fn resolve_external_references(&self, context: &RequestContext, items: &mut [&mut ExternalReferenceRequest]) {
        self.tags.resolve_external_references(context, items).await
    }

    async fn read(
        &self,
        context: &RequestContext,
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
        nodes_to_read: &mut [&mut ReadNode],
    ) -> Result<(), StatusCode> {
        let Some(capture) = trace::global().capture() else {
            return self.read_tags(context, max_age, timestamps_to_return, nodes_to_read, None).await;
        };
        let mut values = capture.include_values.then(|| Values::new(capture.max_nodes));
        let done = self.read_tags(context, max_age, timestamps_to_return, nodes_to_read, values.as_mut()).await;
        let notes = nodes_to_read.iter().enumerate().map(|(i, n)| NodeNote {
            node: trace::shown(&n.node().node_id),
            status: Some(trace::shown(n.status())),
            value: values.as_mut().and_then(|v| v.take(i)),
        });
        note(context, capture, &["Read"], nodes_to_read.len(), notes);
        done
    }

    async fn history_read_raw_modified(
        &self,
        context: &RequestContext,
        details: &ReadRawModifiedDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.tags.history_read_raw_modified(context, details, nodes, timestamps_to_return).await
    }

    async fn history_read_processed(
        &self,
        context: &RequestContext,
        details: &ReadProcessedDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.tags.history_read_processed(context, details, nodes, timestamps_to_return).await
    }

    async fn history_read_at_time(
        &self,
        context: &RequestContext,
        details: &ReadAtTimeDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.tags.history_read_at_time(context, details, nodes, timestamps_to_return).await
    }

    async fn history_read_events(
        &self,
        context: &RequestContext,
        details: &ReadEventDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.tags.history_read_events(context, details, nodes, timestamps_to_return).await
    }

    async fn history_read_annotations(
        &self,
        context: &RequestContext,
        details: &ReadAnnotationDataDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.tags.history_read_annotations(context, details, nodes, timestamps_to_return).await
    }

    async fn write(&self, context: &RequestContext, nodes_to_write: &mut [&mut WriteNode]) -> Result<(), StatusCode> {
        let done = self.tags.write(context, nodes_to_write).await;
        if let Some(dynamic) = &self.dynamic {
            // a write never makes a dynamic tag, and one that is not there yet is as read only as one that is
            for n in nodes_to_write.iter_mut() {
                if n.status() == StatusCode::BadNodeIdUnknown && dynamic.is_write_target(&self.tags, &n.value().node_id)
                {
                    n.set_status(StatusCode::BadNotWritable);
                }
            }
        }
        if let Some(capture) = trace::global().capture() {
            let notes = nodes_to_write.iter().map(|n| NodeNote {
                node: trace::shown(&n.value().node_id),
                status: Some(trace::shown(n.status())),
                value: n.value().value.value.as_ref().filter(|_| capture.include_values).map(trace::text),
            });
            note(context, capture, &["Write"], nodes_to_write.len(), notes);
        }
        done
    }

    async fn history_update(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut HistoryUpdateNode],
    ) -> Result<(), StatusCode> {
        self.tags.history_update(context, nodes).await
    }

    async fn browse(&self, context: &RequestContext, nodes_to_browse: &mut [BrowseNode]) -> Result<(), StatusCode> {
        let done = self.tags.browse(context, nodes_to_browse).await;
        if let Some(capture) = trace::global().capture() {
            let notes = nodes_to_browse.iter().map(|n| plain(n.node_id(), None));
            note(context, capture, &["Browse", "BrowseNext"], nodes_to_browse.len(), notes);
        }
        done
    }

    async fn translate_browse_paths_to_node_ids(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut BrowsePathItem],
    ) -> Result<(), StatusCode> {
        let done = self.translate(context, nodes).await;
        if let Some(capture) = trace::global().capture() {
            // the first turn of each path: the node it begins at
            let first = || nodes.iter().filter(|n| n.iteration_number() == 0);
            let notes = first().map(|n| plain(n.node_id(), Some(n.status())));
            note(context, capture, &["TranslateBrowsePathsToNodeIds"], first().count(), notes);
        }
        done
    }

    async fn register_nodes(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut RegisterNodeItem],
    ) -> Result<(), StatusCode> {
        let done = self.tags.register_nodes(context, nodes).await;
        if let Some(capture) = trace::global().capture() {
            let notes = nodes.iter().map(|n| plain(n.node_id(), None));
            note(context, capture, &["RegisterNodes"], nodes.len(), notes);
        }
        done
    }

    async fn unregister_nodes(&self, context: &RequestContext, nodes: &[&NodeId]) -> Result<(), StatusCode> {
        if let Some(capture) = trace::global().capture() {
            note(context, capture, &["UnregisterNodes"], nodes.len(), nodes.iter().map(|n| plain(n, None)));
        }
        self.tags.unregister_nodes(context, nodes).await
    }

    async fn create_monitored_items(
        &self,
        context: &RequestContext,
        items: &mut [&mut CreateMonitoredItem],
    ) -> Result<(), StatusCode> {
        let done = self.create_items(context, items).await;
        if let Some(capture) = trace::global().capture() {
            let notes = items.iter().map(|i| plain(&i.item_to_monitor().node_id, Some(i.status_code())));
            note(context, capture, &["CreateMonitoredItems"], items.len(), notes);
        }
        done
    }
    async fn modify_monitored_items(&self, context: &RequestContext, items: &[&MonitoredItemUpdateRef]) {
        if let Some(capture) = trace::global().capture() {
            let notes = items.iter().map(|i| plain(i.node_id(), Some(i.status_code())));
            note(context, capture, &["ModifyMonitoredItems"], items.len(), notes);
        }
        self.tags.modify_monitored_items(context, items).await
    }

    async fn set_monitoring_mode(&self, context: &RequestContext, mode: MonitoringMode, items: &[&MonitoredItemRef]) {
        if let Some(capture) = trace::global().capture() {
            let notes = items.iter().map(|i| plain(i.node_id(), None));
            note(context, capture, &["SetMonitoringMode"], items.len(), notes);
        }
        self.tags.set_monitoring_mode(context, mode, items).await
    }

    async fn delete_monitored_items(&self, context: &RequestContext, items: &[&MonitoredItemRef]) {
        if let Some(dynamic) = &self.dynamic {
            dynamic.items_removed(items.iter().map(|i| i.handle()));
        }
        if let Some(capture) = trace::global().capture() {
            let notes = items.iter().map(|i| plain(i.node_id(), None));
            note(context, capture, &["DeleteMonitoredItems", "DeleteSubscriptions"], items.len(), notes);
        }
        self.tags.delete_monitored_items(context, items).await
    }

    async fn query(&self, context: &RequestContext, request: &mut QueryRequest) -> Result<(), StatusCode> {
        self.tags.query(context, request).await
    }

    async fn call(&self, context: &RequestContext, methods_to_call: &mut [&mut MethodCall]) -> Result<(), StatusCode> {
        let done = self.tags.call(context, methods_to_call).await;
        if let Some(capture) = trace::global().capture() {
            let notes = methods_to_call.iter().map(|m| plain(m.method_id(), Some(m.status())));
            note(context, capture, &["Call"], methods_to_call.len(), notes);
        }
        done
    }

    // The services that change the tree empty the index whatever their answer (the stack refuses them for this node
    // manager, `BadServiceUnsupported`; if that ever changes the index follows).
    async fn add_nodes(
        &self,
        context: &RequestContext,
        nodes_to_add: &mut [&mut AddNodeItem],
    ) -> Result<(), StatusCode> {
        let done = self.tags.add_nodes(context, nodes_to_add).await;
        self.index.invalidate();
        done
    }

    async fn add_references(
        &self,
        context: &RequestContext,
        references_to_add: &mut [&mut AddReferenceItem],
    ) -> Result<(), StatusCode> {
        let done = self.tags.add_references(context, references_to_add).await;
        self.index.invalidate();
        done
    }

    async fn delete_nodes(
        &self,
        context: &RequestContext,
        nodes_to_delete: &mut [&mut DeleteNodeItem],
    ) -> Result<(), StatusCode> {
        let done = self.tags.delete_nodes(context, nodes_to_delete).await;
        self.index.invalidate();
        done
    }

    async fn delete_node_references(&self, context: &RequestContext, to_delete: &[&DeleteNodeItem]) {
        self.tags.delete_node_references(context, to_delete).await;
        self.index.invalidate();
    }

    async fn delete_references(
        &self,
        context: &RequestContext,
        references_to_delete: &mut [&mut DeleteReferenceItem],
    ) -> Result<(), StatusCode> {
        let done = self.tags.delete_references(context, references_to_delete).await;
        self.index.invalidate();
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::server::address_space::{ObjectBuilder, VariableBuilder};
    use opcua::types::{DataTypeId, NodeClass, ObjectId, ReferenceTypeId};

    use opentag_core::config::{DType, Device, Scale, Tag, TagGroup};

    use crate::address::plan_device;
    use crate::server::add_device_nodes;

    fn tree() -> DefaultTypeTree {
        use ReferenceTypeId::*;
        let mut t = DefaultTypeTree::new();
        for (id, parent) in [
            (HierarchicalReferences, References),
            (NonHierarchicalReferences, References),
            (HasChild, HierarchicalReferences),
            (Organizes, HierarchicalReferences),
            (Aggregates, HasChild),
            (HasComponent, Aggregates),
            (HasProperty, Aggregates),
            (HasSubtype, HasChild),
            (HasTypeDefinition, NonHierarchicalReferences),
        ] {
            t.add_type_node(&id.into(), &parent.into(), NodeClass::ReferenceType);
        }
        t
    }

    fn q(name: &str) -> QualifiedName {
        QualifiedName::new(2, name)
    }

    fn id(path: &str) -> NodeId {
        NodeId::new(2, path.to_string())
    }

    /// A plant like the ones the server builds, plus the shapes it does not: a device of 120 tags (some scaled, with
    /// properties) in two groups, an empty device, a folder with two children of one browse name, a child linked by two
    /// reference types, a reference to a node of the namespace that does not exist and a reference to a node of another
    /// namespace that this manager does not hold.
    fn space() -> AddressSpace {
        let mut sp = AddressSpace::new();
        sp.add_namespace("urn:test", 2);
        let mut tags: Vec<Tag> = (0..120)
            .map(|i| {
                let mut t = Tag::new(&format!("T{i:03}"), "40001", DType::Uint16);
                if i % 7 == 0 {
                    t.scale = Some(Box::new(Scale {
                        raw_hi: 100.0,
                        eng_hi: 10.0,
                        units: Some("bar".into()),
                        ..Scale::default()
                    }));
                }
                t
            })
            .collect();
        tags.extend((0..40).map(|i| Tag::new(&format!("Pump.M{i:02}"), "40001", DType::Uint16)));
        tags.extend((0..40).map(|i| Tag::new(&format!("Pump.Motor.S{i:02}"), "40001", DType::Uint16)));
        let mut dev = Device::new("L/P", "L", "P", "modbus_tcp", "192.0.2.1", 502, tags);
        dev.groups = vec![TagGroup::new("Spare")];
        let mut channels = HashSet::new();
        add_device_nodes(&mut sp, 2, &plan_device(&dev), "L", &dev, &mut channels, false);
        let small =
            Device::new("L/Q", "L", "Q", "modbus_tcp", "192.0.2.1", 502, vec![Tag::new("A", "1", DType::Int16)]);
        add_device_nodes(&mut sp, 2, &plan_device(&small), "L", &small, &mut channels, false);
        let empty = Device::new("L/E", "L", "E", "modbus_tcp", "192.0.2.1", 502, vec![]);
        add_device_nodes(&mut sp, 2, &plan_device(&empty), "L", &empty, &mut channels, false);

        // a folder with 40 children, two of which are named alike (different NodeIds), one of them also linked a second way
        let dup = id("L.P.Dup");
        ObjectBuilder::new(&dup, q("Dup"), "Dup").is_folder().organized_by(id("L.P")).insert(&mut sp);
        for i in 0..40 {
            let n = id(&format!("L.P.Dup.C{i}"));
            VariableBuilder::new(&n, q(&format!("C{i}")), "c")
                .data_type(DataTypeId::Int32)
                .component_of(dup.clone())
                .insert(&mut sp);
        }
        let twin = id("L.P.Dup.Twin");
        VariableBuilder::new(&twin, q("C3"), "twin")
            .data_type(DataTypeId::Int32)
            .component_of(dup.clone())
            .insert(&mut sp);
        // C4 is organized by the folder as well as its component
        sp.insert_reference(&dup, &id("L.P.Dup.C4"), ReferenceTypeId::Organizes);
        // a reference to a node of this namespace that is not there, and one to a node of another namespace
        sp.insert_reference(&dup, &id("L.P.Dup.Ghost"), ReferenceTypeId::Organizes);
        sp.insert_reference(&dup, &NodeId::new(5, "elsewhere"), ReferenceTypeId::Organizes);
        sp
    }

    /// The Objects folder and every node that can be reached from it by forward references (the foreign ones included).
    fn reachable(sp: &AddressSpace, tree: &DefaultTypeTree) -> Vec<NodeId> {
        let root = NodeId::from(ObjectId::ObjectsFolder);
        let mut seen: HashSet<NodeId> = HashSet::from([root.clone()]);
        let mut todo = vec![root.clone()];
        let mut all = vec![root];
        while let Some(n) = todo.pop() {
            for rf in sp.find_references(&n, None::<(NodeId, bool)>, tree, BrowseDirection::Forward) {
                if seen.insert(rf.target_node.clone()) {
                    todo.push(rf.target_node.clone());
                    all.push(rf.target_node.clone());
                }
            }
        }
        all
    }

    fn element(ty: Option<ReferenceTypeId>, subtypes: bool, inverse: bool, name: Option<&str>) -> RelativePathElement {
        RelativePathElement {
            reference_type_id: ty.map(NodeId::from).unwrap_or_else(NodeId::null),
            is_inverse: inverse,
            include_subtypes: subtypes,
            target_name: name
                .map(|n| n.strip_prefix("0:").map_or_else(|| q(n), |m| QualifiedName::new(0, m)))
                .unwrap_or_else(QualifiedName::null),
        }
    }

    /// What `step` finds, as text, sorted (the stack's order is that of a hash set).
    fn found(
        sp: &AddressSpace,
        tree: &DefaultTypeTree,
        index: Option<&ChildIndex>,
        from: &NodeId,
        e: &RelativePathElement,
    ) -> Vec<String> {
        let (mut seen, mut hits) = (HashSet::new(), Vec::new());
        step(sp, tree, index, from, e, &mut seen, &mut hits);
        let mut out: Vec<String> = hits.iter().map(|(n, u)| format!("{n} {u:?}")).collect();
        out.sort();
        let mut s: Vec<String> = seen.iter().map(|n| format!("seen {n}")).collect();
        s.sort();
        out.extend(s);
        out
    }

    /// The index answers exactly what the stack's walk answers, for every node of the space as the starting point and every
    /// kind of element: with and without a reference type, with and without subtypes, forward and inverse, a name present, absent,
    /// of another case, of another namespace, and the null name.
    #[test]
    fn the_index_gives_the_answer_of_the_walk_for_every_element_from_every_node() {
        let (sp, tree) = (space(), tree());
        let index = ChildIndex::default();
        let mut nodes = reachable(&sp, &tree);
        nodes.push(id("nothing.here"));
        assert!(nodes.len() > 250, "{} nodes", nodes.len());
        let names: Vec<Option<&str>> = vec![
            None,
            Some("T005"),
            Some("t005"),
            Some("T999"),
            Some("EURange"),
            Some("0:EURange"),
            Some("0:EngineeringUnits"),
            Some("C3"),
            Some("C4"),
            Some("Dup"),
            Some("Pump"),
            Some("Motor"),
            Some("S07"),
            Some("L"),
            Some("P"),
            Some("FolderType"),
            Some(""),
        ];
        let types = [
            None,
            Some(ReferenceTypeId::Organizes),
            Some(ReferenceTypeId::HasComponent),
            Some(ReferenceTypeId::HasProperty),
            Some(ReferenceTypeId::HasTypeDefinition),
            Some(ReferenceTypeId::HierarchicalReferences),
            Some(ReferenceTypeId::Aggregates),
            Some(ReferenceTypeId::References),
            Some(ReferenceTypeId::HasSubtype),
        ];
        let mut asked = 0;
        let mut non_empty = 0;
        for from in &nodes {
            for ty in types {
                for subtypes in [true, false] {
                    for inverse in [false, true] {
                        for name in &names {
                            let e = element(ty, subtypes, inverse, *name);
                            let walk = found(&sp, &tree, None, from, &e);
                            let indexed = found(&sp, &tree, Some(&index), from, &e);
                            assert_eq!(walk, indexed, "from {from} {e:?}");
                            asked += 1;
                            non_empty += usize::from(!walk.is_empty());
                        }
                    }
                }
            }
        }
        let (folders, refs) = index.size();
        assert!(folders >= 3 && refs >= 200, "the index was not used: {folders} folders, {refs} references");
        assert!(non_empty > 1000, "only {non_empty} of {asked} questions had an answer");
    }

    /// The same, for whole paths, from the Objects folder and from the middle of the tree, as the service asks them.
    #[test]
    fn whole_paths_give_the_same_answers() {
        let (sp, tree) = (space(), tree());
        let index = ChildIndex::default();
        let h = ReferenceTypeId::HierarchicalReferences;
        let path = |names: &[&str]| -> Vec<RelativePathElement> {
            names.iter().map(|n| element(Some(h), true, false, Some(n))).collect()
        };
        let from = NodeId::from(ObjectId::ObjectsFolder);
        let paths: Vec<(NodeId, Vec<RelativePathElement>)> = vec![
            (from.clone(), path(&["L", "P", "T005"])),
            (from.clone(), path(&["L", "P", "T007", "0:EURange"])),
            (from.clone(), path(&["L", "P", "T007", "0:EngineeringUnits"])),
            (from.clone(), path(&["L", "P", "Pump", "Motor", "S07"])),
            (from.clone(), path(&["L", "P", "Pump", "Motor", "s07"])),
            (from.clone(), path(&["L", "P", "Dup", "C3"])),
            (from.clone(), path(&["L", "P", "Dup", "C4"])),
            (from.clone(), path(&["L", "P", "Dup", "Ghost"])),
            (from.clone(), path(&["L", "P", "Missing", "T005"])),
            (from.clone(), path(&["L", "Q", "A"])),
            (id("L.P"), path(&["Pump", "Motor"])),
            (id("L.P"), vec![element(Some(h), true, false, Some("T005")), element(None, true, true, Some("P"))]),
            (id("L.P.T005"), vec![element(Some(ReferenceTypeId::HasComponent), false, true, Some("P"))]),
        ];
        for (start, elements) in &paths {
            let mut walked: Vec<String> =
                walk(&sp, &tree, None, start, elements).iter().map(|r| format!("{r:?}")).collect();
            let mut indexed: Vec<String> =
                walk(&sp, &tree, Some(&index), start, elements).iter().map(|r| format!("{r:?}")).collect();
            walked.sort();
            indexed.sort();
            assert_eq!(walked, indexed, "from {start}: {elements:?}");
        }
        // and the answers are the ones a client expects
        let ends = |names: &[&str]| -> Vec<String> {
            walk(&sp, &tree, Some(&index), &from, &path(names))
                .into_iter()
                .filter(|(_, d, u)| *d == names.len() && u.is_none())
                .map(|(n, _, _)| n.to_string())
                .collect()
        };
        assert_eq!(ends(&["L", "P", "T005"]), ["ns=2;s=L.P.T005"]);
        assert_eq!(ends(&["L", "P", "T007", "0:EURange"]), ["ns=2;s=L.P.T007.EURange"]);
        assert_eq!(ends(&["L", "P", "T007", "0:EngineeringUnits"]), ["ns=2;s=L.P.T007.EngineeringUnits"]);
        assert!(ends(&["L", "P", "T007", "EURange"]).is_empty(), "EURange has the browse name of namespace 0, not 2");
        assert!(ends(&["L", "P", "T008", "0:EURange"]).is_empty(), "a tag that is not scaled has no properties");
        assert_eq!(ends(&["L", "P", "T005x"]).len(), 0);
        let mut twins = ends(&["L", "P", "Dup", "C3"]);
        twins.sort();
        assert_eq!(twins, ["ns=2;s=L.P.Dup.C3", "ns=2;s=L.P.Dup.Twin"], "a browse name two nodes share gives both");
        assert_eq!(ends(&["L", "P", "Dup", "C4"]), ["ns=2;s=L.P.Dup.C4"], "two references to a node are one target");
    }

    /// A reference to a node of another namespace is left for the node manager that owns it, with the browse name to match:
    /// that is the stack's rule, and the index keeps those references apart and answers it.
    #[test]
    fn a_node_of_another_namespace_is_handed_on_with_the_name_to_match() {
        let (sp, tree) = (space(), tree());
        let index = ChildIndex::default();
        let e = element(Some(ReferenceTypeId::Organizes), false, false, Some("whatever"));
        let hit = found(&sp, &tree, Some(&index), &id("L.P.Dup"), &e);
        assert_eq!(hit, vec![format!("ns=5;s=elsewhere {:?}", Some(q("whatever")))]);
        assert_eq!(hit, found(&sp, &tree, None, &id("L.P.Dup"), &e));
        // the reference type of the element decides: a HasComponent does not reach it
        let e = element(Some(ReferenceTypeId::HasComponent), false, false, Some("whatever"));
        assert!(found(&sp, &tree, Some(&index), &id("L.P.Dup"), &e).is_empty());
        assert!(index.size().0 >= 1);
    }

    /// Only a node with [`MIN_INDEXED`] forward references or more is indexed; the ones below are walked.
    #[test]
    fn only_a_big_folder_is_indexed() {
        let (sp, tree) = (space(), tree());
        let index = ChildIndex::default();
        let e = element(Some(ReferenceTypeId::HierarchicalReferences), true, false, Some("A"));
        assert_eq!(found(&sp, &tree, Some(&index), &id("L.Q"), &e), ["ns=2;s=L.Q.A None", "seen ns=2;s=L.Q.A"]);
        assert_eq!(index.size(), (0, 0), "a folder of one tag is not indexed");
        let e = element(Some(ReferenceTypeId::HierarchicalReferences), true, false, Some("T005"));
        assert_eq!(found(&sp, &tree, Some(&index), &id("L.P"), &e), ["ns=2;s=L.P.T005 None", "seen ns=2;s=L.P.T005"]);
        let (folders, refs) = index.size();
        assert_eq!(folders, 1);
        // 120 tags, the 2 groups, the empty group, Dup, and the type definition
        assert!(refs >= 120, "{refs}");
    }

    /// A hash is not a name: an entry that sits under another name's hash is never an answer, and a node that is gone is not
    /// one either.
    #[test]
    fn a_candidate_is_checked_against_the_node() {
        let (mut sp, tree) = (space(), tree());
        let index = ChildIndex::default();
        let e = element(Some(ReferenceTypeId::HierarchicalReferences), true, false, Some("T005"));
        let folder = id("L.P");
        assert_eq!(found(&sp, &tree, Some(&index), &folder, &e).len(), 2);
        // put T006 where T005 is looked up (a collision): it must not answer
        {
            let mut kept = index.folders.write().unwrap();
            let children = kept.get(&folder).unwrap().clone();
            let (_, slot) = children.by_name.iter().find(|(k, _)| **k == name_key(&q("T006"))).unwrap();
            let wrong = Entry { reference_type: slot.entries()[0].reference_type, target: id("L.P.T006") };
            let mut by_name = HashMap::new();
            by_name.insert(name_key(&q("T005")), Slot::One(wrong));
            let tampered = Children { types: children.types.clone(), by_name, foreign: Vec::new() };
            kept.insert(folder.clone(), Arc::new(tampered));
        }
        assert!(found(&sp, &tree, Some(&index), &folder, &e).is_empty(), "T006 answered for T005");
        // a node removed from the space after the index was built is not found either
        index.invalidate();
        assert_eq!(found(&sp, &tree, Some(&index), &folder, &e).len(), 2);
        sp.delete(&id("L.P.T005"), true);
        assert!(found(&sp, &tree, Some(&index), &folder, &e).is_empty());
    }

    /// The index follows the tree: a node added is found once the index is invalidated (the server does it after every change),
    /// and a folder whose index was kept is rebuilt.
    #[test]
    fn invalidating_the_index_makes_it_follow_the_tree() {
        let (mut sp, tree) = (space(), tree());
        let index = ChildIndex::default();
        let folder = id("L.P");
        let e = element(Some(ReferenceTypeId::HierarchicalReferences), true, false, Some("Late"));
        assert!(found(&sp, &tree, Some(&index), &folder, &e).is_empty());
        assert_eq!(index.size().0, 1);
        VariableBuilder::new(&id("L.P.Late"), q("Late"), "Late")
            .data_type(DataTypeId::Int32)
            .component_of(folder.clone())
            .insert(&mut sp);
        // the stale index does not know it, and the stack's walk does: that is what `invalidate` is for
        assert!(found(&sp, &tree, Some(&index), &folder, &e).is_empty());
        assert_eq!(found(&sp, &tree, None, &folder, &e).len(), 2);
        index.invalidate();
        assert_eq!(index.size(), (0, 0));
        assert_eq!(found(&sp, &tree, Some(&index), &folder, &e), found(&sp, &tree, None, &folder, &e));
        assert_eq!(found(&sp, &tree, Some(&index), &folder, &e).len(), 2);
    }

    /// The numbers of the index at 100,000 children, in memory and in time: `cargo test --release -p opentag-north-opcua
    /// --lib index_of_100k -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn index_of_100k_children() {
        let mut sp = AddressSpace::new();
        sp.add_namespace("urn:test", 2);
        let tree = tree();
        let dev = id("L.P");
        ObjectBuilder::new(&dev, q("P"), "P")
            .is_folder()
            .organized_by(NodeId::from(ObjectId::ObjectsFolder))
            .insert(&mut sp);
        for i in 0..100_000 {
            VariableBuilder::new(&id(&format!("L.P.T{i:05}")), q(&format!("T{i:05}")), "t")
                .data_type(DataTypeId::Int32)
                .component_of(dev.clone())
                .insert(&mut sp);
        }
        let index = ChildIndex::default();
        let e = element(Some(ReferenceTypeId::HierarchicalReferences), true, false, Some("T09999"));
        let rss_mb = || {
            let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            let kb = s
                .lines()
                .find(|l| l.starts_with("VmRSS"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok());
            kb.unwrap_or(0.0) / 1024.0
        };
        let before = rss_mb();
        let t = std::time::Instant::now();
        assert_eq!(found(&sp, &tree, None, &dev, &e).len(), 2);
        let walk = t.elapsed();
        let t = std::time::Instant::now();
        assert_eq!(found(&sp, &tree, Some(&index), &dev, &e).len(), 2);
        let first = t.elapsed();
        let t = std::time::Instant::now();
        for _ in 0..1000 {
            assert_eq!(found(&sp, &tree, Some(&index), &dev, &e).len(), 2);
        }
        println!(
            "walk {walk:?} a path element; index built and used {first:?}; then {:?} each; the index of {} references holds {:.1} MB",
            t.elapsed() / 1000,
            index.size().1,
            rss_mb() - before
        );
    }
}
