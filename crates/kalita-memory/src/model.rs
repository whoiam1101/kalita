/*!
 * Deterministic in-memory graph fold over project memory events, including
 * adjacency indices, cycle-safe `supersedes` traversal, and automatic `[stale]`
 * calculation against current file content hashes.
 */
use crate::schema::{Edge, EdgeKind, MemoryEvent, Node, NodeKind, normalize_anchor_path};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Deterministic folded project memory graph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Graph {
    nodes: BTreeMap<String, Node>,
    edges: Vec<Edge>,
    outgoing: BTreeMap<String, Vec<usize>>,
    incoming: BTreeMap<String, Vec<usize>>,
}

impl Graph {
    /// Create an empty memory graph.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Deterministically fold an ordered sequence of [`MemoryEvent`]s into a [`Graph`].
    ///
    /// Duplicate `(from, kind, to)` edges keep the latest event's metadata (e.g., refreshed
    /// `content_hash`), and the resulting edge list and adjacency indices are canonically sorted.
    #[must_use]
    pub fn from_events(events: impl IntoIterator<Item = MemoryEvent>) -> Self {
        let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
        let mut edge_map: BTreeMap<(String, EdgeKind, String), Edge> = BTreeMap::new();

        for event in events {
            match event {
                MemoryEvent::UpsertNode { node } => {
                    nodes.insert(node.id.clone(), node);
                }
                MemoryEvent::AddEdge { edge } => {
                    edge_map.insert((edge.from.clone(), edge.kind, edge.to.clone()), edge);
                }
                MemoryEvent::Batch {
                    nodes: batch_nodes,
                    edges: batch_edges,
                } => {
                    for node in batch_nodes {
                        nodes.insert(node.id.clone(), node);
                    }
                    for edge in batch_edges {
                        edge_map.insert((edge.from.clone(), edge.kind, edge.to.clone()), edge);
                    }
                }
            }
        }

        Self::from_parts(nodes, edge_map.into_values().collect())
    }

    /// Construct a graph from pre-deduplicated nodes and edges.
    #[must_use]
    pub fn from_parts(nodes: BTreeMap<String, Node>, mut edges: Vec<Edge>) -> Self {
        edges.sort_by(|a, b| {
            a.from
                .cmp(&b.from)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.to.cmp(&b.to))
        });

        let mut outgoing: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut incoming: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (idx, edge) in edges.iter().enumerate() {
            outgoing.entry(edge.from.clone()).or_default().push(idx);
            incoming.entry(edge.to.clone()).or_default().push(idx);
        }

        Self {
            nodes,
            edges,
            outgoing,
            incoming,
        }
    }

    /// All nodes indexed by ID in sorted order.
    #[must_use]
    pub fn nodes(&self) -> &BTreeMap<String, Node> {
        &self.nodes
    }

    /// All deduplicated edges in deterministic sorted order.
    #[must_use]
    pub fn edges(&self) -> &[Edge] {
        &self.edges
    }

    /// Look up a node by exact ID.
    #[must_use]
    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.get(id)
    }

    /// Resolve a target string by exact node ID or by matching a `File` anchor path.
    #[must_use]
    pub fn resolve_node_id(&self, id_or_file: &str) -> Option<&str> {
        if let Some((key, _)) = self.nodes.get_key_value(id_or_file) {
            return Some(key.as_str());
        }
        let norm = normalize_anchor_path(id_or_file);
        for (id, node) in &self.nodes {
            if node.kind == NodeKind::File {
                if let Some(path) = &node.path
                    && normalize_anchor_path(path) == norm
                {
                    return Some(id.as_str());
                }
                if normalize_anchor_path(&node.title) == norm {
                    return Some(id.as_str());
                }
            }
        }
        None
    }

    /// Outgoing edges originating at `id`.
    #[must_use]
    pub fn outgoing_edges(&self, id: &str) -> Vec<&Edge> {
        self.outgoing
            .get(id)
            .map(|indices| indices.iter().map(|&idx| &self.edges[idx]).collect())
            .unwrap_or_default()
    }

    /// Incoming edges targeting `id`.
    #[must_use]
    pub fn incoming_edges(&self, id: &str) -> Vec<&Edge> {
        self.incoming
            .get(id)
            .map(|indices| indices.iter().map(|&idx| &self.edges[idx]).collect())
            .unwrap_or_default()
    }

    /// Total degree (outgoing + incoming edges) of `id`.
    #[must_use]
    pub fn degree(&self, id: &str) -> usize {
        let out_deg = self.outgoing.get(id).map_or(0, Vec::len);
        let in_deg = self.incoming.get(id).map_or(0, Vec::len);
        out_deg + in_deg
    }

    /// Returns `true` if another existing node has an outgoing `Supersedes` edge to `id`.
    #[must_use]
    pub fn is_superseded(&self, id: &str) -> bool {
        self.incoming_edges(id)
            .into_iter()
            .any(|edge| edge.kind == EdgeKind::Supersedes && self.nodes.contains_key(&edge.from))
    }

    /// Set of all superseded node IDs in the graph.
    #[must_use]
    pub fn superseded_ids(&self) -> BTreeSet<String> {
        self.nodes
            .keys()
            .filter(|id| self.is_superseded(id))
            .cloned()
            .collect()
    }

    /// Walk the outgoing `Supersedes` chain starting from `id`, protected against cycles.
    ///
    /// Returns `[node(id), older_1, older_2, ...]`, or empty if `id` is not in the graph.
    #[must_use]
    pub fn supersedes_chain(&self, id: &str) -> Vec<&Node> {
        let Some(start) = self.nodes.get(id) else {
            return Vec::new();
        };
        let mut chain = vec![start];
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        visited.insert(start.id.as_str());

        let mut queue: VecDeque<&str> = VecDeque::new();
        queue.push_back(start.id.as_str());
        while let Some(current) = queue.pop_front() {
            for edge in self.outgoing_edges(current) {
                if edge.kind == EdgeKind::Supersedes
                    && let Some(target) = self.nodes.get(&edge.to)
                    && visited.insert(target.id.as_str())
                {
                    chain.push(target);
                    queue.push_back(target.id.as_str());
                }
            }
        }
        chain
    }

    /// Walk incoming `Supersedes` edges to find newer replacements of `id`, protected against cycles.
    #[must_use]
    pub fn superseded_by(&self, id: &str) -> Vec<&Node> {
        if !self.nodes.contains_key(id) {
            return Vec::new();
        }
        let mut replacements = Vec::new();
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        visited.insert(id);

        let mut queue: VecDeque<&str> = VecDeque::new();
        queue.push_back(id);
        while let Some(current) = queue.pop_front() {
            for edge in self.incoming_edges(current) {
                if edge.kind == EdgeKind::Supersedes
                    && let Some(newer) = self.nodes.get(&edge.from)
                    && visited.insert(newer.id.as_str())
                {
                    replacements.push(newer);
                    queue.push_back(newer.id.as_str());
                }
            }
        }
        replacements
    }

    /// Collect all distinct file paths referenced by `File` nodes anchored via `AnchoredTo`.
    #[must_use]
    pub fn anchored_file_paths(&self) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        for edge in &self.edges {
            if edge.kind == EdgeKind::AnchoredTo
                && let Some(target) = self.nodes.get(&edge.to)
                && target.kind == NodeKind::File
            {
                let path = target.path.as_deref().unwrap_or(target.title.as_str());
                paths.insert(normalize_anchor_path(path).to_owned());
            }
        }
        paths
    }

    /// Compute the set of `[stale]` node IDs given current file content hashes.
    ///
    /// A node is marked stale if any of its `AnchoredTo` edges targets a `File` node whose
    /// recorded `content_hash` differs from `current_file_hashes.get(file_path)` (including
    /// missing/deleted files represented by `None` or absence from the map).
    #[must_use]
    pub fn compute_stale(
        &self,
        current_file_hashes: &BTreeMap<String, Option<String>>,
    ) -> BTreeSet<String> {
        let normalized_hashes: BTreeMap<&str, Option<&str>> = current_file_hashes
            .iter()
            .map(|(k, v)| (normalize_anchor_path(k), v.as_deref()))
            .collect();

        let mut stale = BTreeSet::new();
        for edge in &self.edges {
            if edge.kind != EdgeKind::AnchoredTo {
                continue;
            }
            let Some(target) = self.nodes.get(&edge.to) else {
                continue;
            };
            if target.kind != NodeKind::File {
                continue;
            }
            let file_path =
                normalize_anchor_path(target.path.as_deref().unwrap_or(target.title.as_str()));
            if let Some(recorded_hash) = &edge.content_hash {
                let current = normalized_hashes.get(file_path).copied().flatten();
                if current != Some(recorded_hash.as_str()) {
                    stale.insert(edge.from.clone());
                }
            } else if matches!(normalized_hashes.get(file_path), Some(None)) {
                stale.insert(edge.from.clone());
            }
        }
        stale
    }

    /// Count undirected connected components across all nodes in the graph.
    #[must_use]
    pub fn connected_components(&self) -> usize {
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        let mut components = 0;

        for id in self.nodes.keys() {
            if !visited.insert(id.as_str()) {
                continue;
            }
            components += 1;
            let mut queue: VecDeque<&str> = VecDeque::new();
            queue.push_back(id.as_str());
            while let Some(cur) = queue.pop_front() {
                for edge in self.outgoing_edges(cur) {
                    if let Some(next) = self.nodes.get(&edge.to)
                        && visited.insert(next.id.as_str())
                    {
                        queue.push_back(next.id.as_str());
                    }
                }
                for edge in self.incoming_edges(cur) {
                    if let Some(next) = self.nodes.get(&edge.from)
                        && visited.insert(next.id.as_str())
                    {
                        queue.push_back(next.id.as_str());
                    }
                }
            }
        }
        components
    }

    /// Nodes with zero incoming and zero outgoing edges, sorted by ID.
    #[must_use]
    pub fn orphan_nodes(&self) -> Vec<&Node> {
        self.nodes
            .values()
            .filter(|node| self.degree(&node.id) == 0)
            .collect()
    }

    /// Top `limit` nodes ranked by total degree descending, then ID ascending.
    #[must_use]
    pub fn top_hubs(&self, limit: usize) -> Vec<(&Node, usize)> {
        let mut ranked: Vec<(&Node, usize)> = self
            .nodes
            .values()
            .map(|node| (node, self.degree(&node.id)))
            .filter(|&(_, deg)| deg > 0)
            .collect();
        ranked.sort_by(|(a, da), (b, db)| db.cmp(da).then_with(|| a.id.cmp(&b.id)));
        ranked.truncate(limit);
        ranked
    }
}
