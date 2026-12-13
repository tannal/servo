/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Reference-graph heap diagnostics for Servo.
//!
//! Combines:
//! 1. Rust-side GC roots (`LiveDOMReferences` / `Trusted<T>`) with static type attribution.
//! 2. Per-global out-of-tree (detached) DOM object census and zombie global detection.
//! 3. A generic directed `HeapGraph` with multi-source BFS shortest retaining path computation
//!    and snapshot-diff census support, ready to ingest SpiderMonkey internal JS-to-JS edges
//!    once `mozjs` exposes `JS::ubi::ShortestPaths` / `JS::CallbackTracer`.

use std::collections::{HashMap, HashSet, VecDeque};

use devtools_traits::{
    GlobalHeapSummary, HeapDiagnosticReport, HeapNodeKind, RetainingPath, RetainingPathStep,
    TrustedRootBucket,
};
use js::context::JSContext;
use js::jsapi::{GetNonCCWObjectGlobal, JSGCParamKey};
use js::rust::wrappers2::JS_GetGCParameter;
use profile_traits::mem::perform_memory_report;
use rustc_hash::FxHashMap;
use script_bindings::refcounted::LiveDOMReferences;

use crate::event_loop::document_collection::DocumentCollection;
use crate::runtime::script_runtime::collect_out_of_tree_dom_sizes;

/// A node in the diagnostic reference graph.
#[derive(Clone, Debug)]
pub(crate) struct HeapGraphNode {
    pub(crate) kind: HeapNodeKind,
    pub(crate) label: String,
}

/// A directed reference edge in the diagnostic graph.
#[derive(Clone, Debug)]
pub(crate) struct HeapGraphEdge {
    pub(crate) to: u64,
    pub(crate) label: String,
}

/// Directed reference graph rooted at GC roots, supporting multi-source BFS
/// shortest retaining path queries.
#[derive(Default)]
pub(crate) struct HeapGraph {
    nodes: FxHashMap<u64, HeapGraphNode>,
    edges: FxHashMap<u64, Vec<HeapGraphEdge>>,
    roots: Vec<u64>,
    edge_count: u64,
}

impl HeapGraph {
    pub(crate) fn add_node(&mut self, id: u64, kind: HeapNodeKind, label: impl Into<String>) {
        self.nodes.entry(id).or_insert_with(|| HeapGraphNode {
            kind,
            label: label.into(),
        });
    }

    pub(crate) fn add_root(&mut self, id: u64, label: impl Into<String>) {
        self.add_node(id, HeapNodeKind::GcRoot, label);
        if !self.roots.contains(&id) {
            self.roots.push(id);
        }
    }

    pub(crate) fn add_edge(&mut self, from: u64, to: u64, label: impl Into<String>) {
        self.edges.entry(from).or_default().push(HeapGraphEdge {
            to,
            label: label.into(),
        });
        self.edge_count += 1;
    }

    pub(crate) fn node_count(&self) -> u64 {
        self.nodes.len() as u64
    }

    pub(crate) fn edge_count(&self) -> u64 {
        self.edge_count
    }

    /// Computes shortest retaining paths from any GC root to the specified target nodes
    /// using multi-source BFS. Handles cycles safely and caps both path count and depth
    /// so results remain concise and token-efficient for DevTools and MCP agents.
    pub(crate) fn shortest_paths_to_targets(
        &self,
        targets: &HashSet<u64>,
        max_paths: usize,
        max_depth: usize,
    ) -> Vec<RetainingPath> {
        if targets.is_empty() || self.roots.is_empty() || max_paths == 0 {
            return Vec::new();
        }

        // parent[node] = Some((parent_node_id, edge_label)) for non-root visited nodes,
        // None for roots.
        let mut parent: FxHashMap<u64, Option<(u64, String)>> = FxHashMap::default();
        let mut queue: VecDeque<(u64, usize)> = VecDeque::new();

        for &root in &self.roots {
            if self.nodes.contains_key(&root) && !parent.contains_key(&root) {
                parent.insert(root, None);
                queue.push_back((root, 0));
            }
        }

        let mut found_targets = Vec::new();
        while let Some((current, depth)) = queue.pop_front() {
            if targets.contains(&current) {
                found_targets.push(current);
                if found_targets.len() >= max_paths {
                    break;
                }
            }
            if depth >= max_depth {
                continue;
            }
            if let Some(outgoing) = self.edges.get(&current) {
                for edge in outgoing {
                    if self.nodes.contains_key(&edge.to) && !parent.contains_key(&edge.to) {
                        parent.insert(edge.to, Some((current, edge.label.clone())));
                        queue.push_back((edge.to, depth + 1));
                    }
                }
            }
        }

        found_targets
            .into_iter()
            .filter_map(|target_id| self.reconstruct_path(target_id, &parent))
            .collect()
    }

    fn reconstruct_path(
        &self,
        target_id: u64,
        parent: &FxHashMap<u64, Option<(u64, String)>>,
    ) -> Option<RetainingPath> {
        let target_node = self.nodes.get(&target_id)?;
        let mut chain: Vec<(u64, Option<String>)> = Vec::new();
        let mut cur = target_id;

        loop {
            match parent.get(&cur)? {
                Some((prev, edge_label)) => {
                    chain.push((cur, Some(edge_label.clone())));
                    cur = *prev;
                },
                None => {
                    chain.push((cur, None));
                    break;
                },
            }
        }

        chain.reverse();
        let steps = chain
            .into_iter()
            .filter_map(|(id, edge_label)| {
                let node = self.nodes.get(&id)?;
                Some(RetainingPathStep {
                    node_label: node.label.clone(),
                    node_kind: node.kind,
                    edge_label,
                })
            })
            .collect();

        Some(RetainingPath {
            target_label: target_node.label.clone(),
            target_kind: target_node.kind,
            steps,
        })
    }
}

/// Delta entry produced by comparing two interface/object census snapshots
/// (used for 3-snapshot leak detection workflows).
#[expect(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CensusDelta {
    pub(crate) label: String,
    pub(crate) count_delta: i64,
    pub(crate) bytes_delta: i64,
}

/// Computes positive growth deltas between two `(label -> (count, bytes))` snapshots,
/// sorted descending by byte growth then count growth.
#[expect(dead_code)]
pub(crate) fn diff_census(
    before: &HashMap<String, (u64, u64)>,
    after: &HashMap<String, (u64, u64)>,
) -> Vec<CensusDelta> {
    let mut deltas = Vec::new();
    for (label, &(after_count, after_bytes)) in after {
        let (before_count, before_bytes) = before.get(label).copied().unwrap_or((0, 0));
        let count_delta = after_count as i64 - before_count as i64;
        let bytes_delta = after_bytes as i64 - before_bytes as i64;
        if count_delta > 0 || bytes_delta > 0 {
            deltas.push(CensusDelta {
                label: label.clone(),
                count_delta,
                bytes_delta,
            });
        }
    }
    deltas.sort_by(|a, b| {
        b.bytes_delta
            .cmp(&a.bytes_delta)
            .then_with(|| b.count_delta.cmp(&a.count_delta))
    });
    deltas
}

const ROOT_LIVE_DOM_REFS: u64 = 1;
const MAX_TOP_INTERFACES_PER_GLOBAL: usize = 10;
const MAX_RETAINING_PATHS: usize = 20;
const MAX_RETAINING_PATH_DEPTH: usize = 12;

/// Collects a structured heap reference-graph diagnostic report for the current
/// script thread, combining `LiveDOMReferences` roots, per-global detached DOM
/// counts, zombie globals, and shortest retaining paths.
#[expect(unsafe_code)]
pub(crate) fn collect_heap_diagnostic(
    cx: &mut JSContext,
    documents: &DocumentCollection,
) -> HeapDiagnosticReport {
    let js_gc_bytes = unsafe { JS_GetGCParameter(cx, JSGCParamKey::JSGC_BYTES) } as u64;

    // 1. Collect in-tree DOM objects so out-of-tree (detached) objects can be isolated.
    let mut in_tree_objects = HashSet::new();
    let mut dummy_reports = vec![];
    let mut per_global_sizes = HashMap::new();
    perform_memory_report(|ops| {
        for (_, document) in documents.iter() {
            in_tree_objects.extend(document.collect_reports(&mut dummy_reports, ops));
        }
        per_global_sizes = collect_out_of_tree_dom_sizes(cx, ops, in_tree_objects);
    });

    let mut graph = HeapGraph::default();
    let mut leak_targets: HashSet<u64> = HashSet::new();

    // 2. Register globals (distinguishing live vs zombie globals) and summarize detached DOM.
    let mut globals = Vec::with_capacity(per_global_sizes.len());
    let mut zombie_global_count = 0u64;
    let mut total_detached_dom_objects = 0u64;

    for (&global_addr, global_data) in &per_global_sizes {
        let global_id = global_addr as u64;
        let kind = if global_data.is_zombie {
            zombie_global_count += 1;
            leak_targets.insert(global_id);
            HeapNodeKind::ZombieGlobal
        } else {
            HeapNodeKind::Global
        };
        let suffix = if global_data.is_zombie {
            " [zombie]"
        } else {
            ""
        };
        graph.add_node(global_id, kind, format!("url({}){suffix}", global_data.url));

        let mut detached_dom_objects = 0u64;
        let mut detached_dom_bytes = 0u64;
        let mut top_interfaces: Vec<(String, u64, u64)> = global_data
            .interface_sizes
            .iter()
            .map(|(iface, data)| {
                detached_dom_objects += data.count as u64;
                detached_dom_bytes += data.bytes as u64;
                ((*iface).to_owned(), data.count as u64, data.bytes as u64)
            })
            .collect();
        total_detached_dom_objects += detached_dom_objects;

        top_interfaces.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
        top_interfaces.truncate(MAX_TOP_INTERFACES_PER_GLOBAL);

        globals.push(GlobalHeapSummary {
            url: global_data.url.to_string(),
            is_zombie: global_data.is_zombie,
            detached_dom_objects,
            detached_dom_bytes,
            top_interfaces,
        });
    }
    globals.sort_by(|a, b| {
        b.is_zombie
            .cmp(&a.is_zombie)
            .then_with(|| b.detached_dom_bytes.cmp(&a.detached_dom_bytes))
    });

    // 3. Register Rust-side `Trusted<T>` strong roots and link each pinned reflector
    //    to its owning global (revealing cross-boundary roots holding zombie globals alive).
    graph.add_root(ROOT_LIVE_DOM_REFS, "RustRoot::LiveDOMReferences");
    let trusted_roots: Vec<TrustedRootBucket> = LiveDOMReferences::live_summary()
        .into_iter()
        .map(|(type_name, object_count, ref_count)| TrustedRootBucket {
            type_name: type_name.to_owned(),
            object_count: object_count as u64,
            ref_count: ref_count as u64,
        })
        .collect();

    for (reflector_ptr, type_name, ref_count) in LiveDOMReferences::live_entries() {
        let js_obj = unsafe { (*reflector_ptr).get_jsobject().get() };
        if js_obj.is_null() {
            continue;
        }
        let obj_id = js_obj as usize as u64;
        let short_type = type_name.rsplit("::").next().unwrap_or(type_name);
        graph.add_node(obj_id, HeapNodeKind::DomObject, short_type);
        graph.add_edge(
            ROOT_LIVE_DOM_REFS,
            obj_id,
            format!("Trusted<{short_type}> (refs={ref_count})"),
        );

        let global = unsafe { GetNonCCWObjectGlobal(js_obj) };
        if !global.is_null() {
            let global_id = global as usize as u64;
            graph.add_node(
                global_id,
                HeapNodeKind::Global,
                format!("Global(0x{global_id:x})"),
            );
            graph.add_edge(obj_id, global_id, "owningGlobal");
        }
    }

    // 4. Compute shortest retaining paths to zombie globals (and any other leak targets).
    let retaining_paths =
        graph.shortest_paths_to_targets(&leak_targets, MAX_RETAINING_PATHS, MAX_RETAINING_PATH_DEPTH);

    profile_traits::info_event!(
        "heap.diagnostic",
        category = "memory",
        audience = profile_traits::audience::BOTH,
        js_gc_bytes = js_gc_bytes,
        zombie_globals = zombie_global_count,
        detached_dom_objects = total_detached_dom_objects,
        trusted_root_types = trusted_roots.len() as u64,
        retaining_paths = retaining_paths.len() as u64
    );
    profile_traits::counter_event!(
        "heap.zombie_globals",
        category = "memory",
        audience = profile_traits::audience::ENGINE,
        value = zombie_global_count
    );
    profile_traits::counter_event!(
        "heap.detached_dom_objects",
        category = "memory",
        audience = profile_traits::audience::BOTH,
        value = total_detached_dom_objects
    );

    HeapDiagnosticReport {
        js_gc_bytes,
        trusted_roots,
        globals,
        retaining_paths,
        node_count: graph.node_count(),
        edge_count: graph.edge_count(),
        has_js_internal_edges: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortest_paths_handles_cycles_and_finds_shortest_retainer() {
        let mut graph = HeapGraph::default();
        graph.add_root(1, "RustRoot::LiveDOMReferences");
        graph.add_node(2, HeapNodeKind::DomObject, "AudioContext");
        graph.add_node(3, HeapNodeKind::JsObject, "ClosureEnv");
        graph.add_node(4, HeapNodeKind::ZombieGlobal, "url(https://leak.test/) [zombie]");

        // Longer path: 1 -> 2 -> 3 -> 4 (with cycle 3 -> 2)
        graph.add_edge(1, 2, "Trusted<AudioContext> (refs=1)");
        graph.add_edge(2, 3, "callback");
        graph.add_edge(3, 2, "backref");
        graph.add_edge(3, 4, "global");
        // Direct shorter path: 2 -> 4
        graph.add_edge(2, 4, "owningGlobal");

        let targets = HashSet::from([4]);
        let paths = graph.shortest_paths_to_targets(&targets, 10, 10);
        assert_eq!(paths.len(), 1);
        let path = &paths[0];
        assert_eq!(path.target_kind, HeapNodeKind::ZombieGlobal);
        assert_eq!(path.steps.len(), 3);
        assert_eq!(path.steps[0].node_label, "RustRoot::LiveDOMReferences");
        assert_eq!(path.steps[1].node_label, "AudioContext");
        assert_eq!(
            path.steps[1].edge_label.as_deref(),
            Some("Trusted<AudioContext> (refs=1)")
        );
        assert_eq!(path.steps[2].edge_label.as_deref(), Some("owningGlobal"));
    }

    #[test]
    fn diff_census_reports_only_growing_entries_sorted_by_bytes() {
        let before = HashMap::from([
            ("HTMLDivElement".to_owned(), (10, 1000)),
            ("Text".to_owned(), (50, 500)),
        ]);
        let after = HashMap::from([
            ("HTMLDivElement".to_owned(), (25, 2500)),
            ("Text".to_owned(), (40, 400)),
            ("ArrayBuffer".to_owned(), (2, 8192)),
        ]);

        let deltas = diff_census(&before, &after);
        assert_eq!(
            deltas,
            vec![
                CensusDelta {
                    label: "ArrayBuffer".to_owned(),
                    count_delta: 2,
                    bytes_delta: 8192,
                },
                CensusDelta {
                    label: "HTMLDivElement".to_owned(),
                    count_delta: 15,
                    bytes_delta: 1500,
                },
            ]
        );
    }
}
