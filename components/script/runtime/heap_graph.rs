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
const ROOT_SPIDERMONKEY_JS: u64 = 2;
const MAX_TOP_INTERFACES_PER_GLOBAL: usize = 10;
const MAX_RETAINING_PATHS: usize = 20;
const MAX_RETAINING_PATH_DEPTH: usize = 12;
const MAX_DUMP_HEAP_NODES: u64 = 250_000;
const MAX_DUMP_HEAP_EDGES: u64 = 1_000_000;

fn parse_hex_addr(token: &str) -> Option<u64> {
    let hex = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))?;
    u64::from_str_radix(hex, 16).ok()
}

fn classify_dump_heap_node(desc: &str) -> HeapNodeKind {
    let trimmed = desc.trim();
    if trimmed.starts_with("Object ") ||
        trimmed.starts_with("Function") ||
        trimmed.starts_with("string") ||
        trimmed.starts_with("script") ||
        trimmed.starts_with("shape") ||
        trimmed.starts_with("scope") ||
        trimmed.starts_with("BigInt") ||
        trimmed.starts_with("symbol")
    {
        HeapNodeKind::JsObject
    } else {
        HeapNodeKind::Other
    }
}

/// Incremental line-by-line parser for SpiderMonkey's `js::DumpHeap` output.
/// Keeps peak memory bounded by enforcing node and edge budgets while still
/// draining the stream cleanly.
struct DumpHeapStreamParser {
    in_cells_section: bool,
    current_cell: Option<u64>,
    truncated: bool,
}

impl DumpHeapStreamParser {
    fn new(graph: &mut HeapGraph) -> Self {
        graph.add_root(ROOT_SPIDERMONKEY_JS, "SpiderMonkey::GCRoots");
        Self {
            in_cells_section: false,
            current_cell: None,
            truncated: false,
        }
    }

    fn feed_line(&mut self, raw_line: &str, graph: &mut HeapGraph) {
        if self.truncated {
            return;
        }
        if graph.node_count() >= MAX_DUMP_HEAP_NODES || graph.edge_count() >= MAX_DUMP_HEAP_EDGES {
            self.truncated = true;
            return;
        }

        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            return;
        }
        if line.starts_with("==========") {
            self.in_cells_section = true;
            self.current_cell = None;
            return;
        }

        if !self.in_cells_section {
            // Root entry: `0xADDR B root-description`
            let mut parts = line.splitn(3, char::is_whitespace);
            let Some(addr_str) = parts.next() else {
                return;
            };
            let Some(addr) = parse_hex_addr(addr_str) else {
                return;
            };
            let _color = parts.next();
            let root_desc = parts.next().map(str::trim).unwrap_or("root");
            graph.add_node(addr, HeapNodeKind::JsObject, format!("Cell(0x{addr:x})"));
            graph.add_edge(ROOT_SPIDERMONKEY_JS, addr, root_desc);
            return;
        }

        if let Some(rest) = line.strip_prefix('>') {
            let Some(from) = self.current_cell else {
                return;
            };
            let mut parts = rest.trim_start().splitn(3, char::is_whitespace);
            let Some(target_str) = parts.next() else {
                return;
            };
            let Some(target) = parse_hex_addr(target_str) else {
                return;
            };
            let _color = parts.next();
            let edge_name = parts.next().map(str::trim).unwrap_or("edge");
            graph.add_node(target, HeapNodeKind::JsObject, format!("Cell(0x{target:x})"));
            graph.add_edge(from, target, edge_name);
        } else {
            let mut parts = line.splitn(3, char::is_whitespace);
            let Some(addr_str) = parts.next() else {
                return;
            };
            let Some(addr) = parse_hex_addr(addr_str) else {
                return;
            };
            let _color = parts.next();
            let desc = parts.next().map(str::trim).unwrap_or("Cell");
            let kind = classify_dump_heap_node(desc);
            // Preserve higher-level DOM / ZombieGlobal labels if already registered,
            // otherwise upgrade generic placeholder labels with the real SpiderMonkey description.
            if let Some(existing) = graph.nodes.get_mut(&addr) {
                if existing.label.starts_with("Cell(0x") {
                    existing.kind = kind;
                    existing.label = desc.to_owned();
                }
            } else {
                graph.add_node(addr, kind, desc);
            }
            self.current_cell = Some(addr);
        }
    }
}

/// Parses SpiderMonkey's `js::DumpHeap` textual graph format into `HeapGraph`.
#[cfg_attr(not(test), expect(dead_code))]
pub(crate) fn parse_dump_heap_into_graph(dump: &str, graph: &mut HeapGraph) {
    let mut parser = DumpHeapStreamParser::new(graph);
    for raw_line in dump.lines() {
        parser.feed_line(raw_line, graph);
    }
}

/// Streams SpiderMonkey's internal GC reference graph (roots, cells, and JS-to-JS edges)
/// through an OS pipe directly into `DumpHeapStreamParser`, avoiding large intermediate
/// in-memory buffers that would distort RSS measurements.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[expect(unsafe_code)]
fn dump_spidermonkey_heap_into_graph(cx: &mut JSContext, graph: &mut HeapGraph) -> bool {
    use std::io::{BufRead, BufReader};
    use std::os::fd::FromRawFd;

    #[repr(i32)]
    #[expect(dead_code)]
    enum DumpHeapNurseryBehaviour {
        CollectNurseryBeforeDump = 0,
        IgnoreNurseryObjects = 1,
    }

    unsafe extern "C" {
        #[link_name = "_ZN2js8DumpHeapEP9JSContextP8_IO_FILENS_24DumpHeapNurseryBehaviourEPFmPKvE"]
        fn js_dump_heap(
            cx: *mut js::jsapi::JSContext,
            fp: *mut libc::FILE,
            nursery_behaviour: DumpHeapNurseryBehaviour,
            malloc_size_of: Option<unsafe extern "C" fn(*const std::ffi::c_void) -> usize>,
        );
    }

    let mut fds: [libc::c_int; 2] = [-1, -1];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return false;
    }
    let read_fd = fds[0];
    let write_fd = fds[1];

    let write_fp = unsafe { libc::fdopen(write_fd, c"w".as_ptr()) };
    if write_fp.is_null() {
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        return false;
    }

    // Read end is owned by a scoped reader thread that incrementally parses lines
    // while `js::DumpHeap` writes to the pipe on the script thread.
    let read_file = unsafe { std::fs::File::from_raw_fd(read_fd) };
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut reader = BufReader::with_capacity(64 * 1024, read_file);
            let mut parser = DumpHeapStreamParser::new(graph);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => parser.feed_line(&line, graph),
                }
            }
        });

        unsafe {
            js_dump_heap(
                cx.raw_cx(),
                write_fp,
                DumpHeapNurseryBehaviour::IgnoreNurseryObjects,
                None,
            );
            libc::fclose(write_fp);
        }
    });

    true
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn dump_spidermonkey_heap_into_graph(_cx: &mut JSContext, _graph: &mut HeapGraph) -> bool {
    false
}

/// Collects a structured heap reference-graph diagnostic report for the current
/// script thread, combining `LiveDOMReferences` roots, per-global detached DOM
/// counts, zombie globals, SpiderMonkey internal JS-to-JS edges, and shortest
/// retaining paths.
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

    // 4. Ingest full SpiderMonkey internal JS-to-JS reference edges where supported.
    let has_js_internal_edges = dump_spidermonkey_heap_into_graph(cx, &mut graph);

    // 5. Compute shortest retaining paths to zombie globals (and any other leak targets).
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
        retaining_paths = retaining_paths.len() as u64,
        has_js_internal_edges = has_js_internal_edges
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
        has_js_internal_edges,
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
    fn parse_dump_heap_extracts_js_retaining_path_to_zombie_global() {
        let mut graph = HeapGraph::default();
        graph.add_node(
            0x3000,
            HeapNodeKind::ZombieGlobal,
            "url(https://iframe.test/) [zombie]",
        );

        let sample_dump = "\
# Roots
0x1000 B exact-marking-root
==========
# Zone 0x999
0x1000 B Object Window
> 0x2000 B onMessageHandler
0x2000 B Object Function onMessage
> 0x3000 B fun_environment
0x3000 B Object Window
";
        parse_dump_heap_into_graph(sample_dump, &mut graph);

        let targets = HashSet::from([0x3000]);
        let paths = graph.shortest_paths_to_targets(&targets, 5, 10);
        assert_eq!(paths.len(), 1);
        let steps = &paths[0].steps;
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0].node_label, "SpiderMonkey::GCRoots");
        assert_eq!(steps[1].node_label, "Object Window");
        assert_eq!(steps[1].edge_label.as_deref(), Some("exact-marking-root"));
        assert_eq!(steps[2].node_label, "Object Function onMessage");
        assert_eq!(steps[2].edge_label.as_deref(), Some("onMessageHandler"));
        assert_eq!(steps[3].node_label, "url(https://iframe.test/) [zombie]");
        assert_eq!(steps[3].edge_label.as_deref(), Some("fun_environment"));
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
