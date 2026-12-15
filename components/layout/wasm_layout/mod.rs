/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![allow(unsafe_code)]

//! Generic WebAssembly Component Model (`servo:layout@0.2.0`) layout host.
//!
//! Loads sandboxed `.wasm` layout plugins (starting with `mathml-core.wasm`),
//! exposes minimal scoped host capabilities (`fonts` and `host-context`), and
//! maintains a per-thread pool of `wasmtime::Store` instances so arbitrarily
//! nested custom layout trees (e.g. nested `<mrow>`/`<mfrac>`/`<msqrt>`) can
//! re-enter cleanly on Servo's parallel Rayon layout workers.

pub(crate) mod formatting_context;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use app_units::Au;
use fonts::{FontMetricsType, FontRef};
use rustc_hash::FxHashMap;
use servo_wasm::{COMPONENT_REGISTRY, SERVO_WASM_ENGINE};
use style::Zero;
use style::context::SharedStyleContext;
use style::properties::ComputedValues;
use wasmtime::Store;
use wasmtime::component::{Component, Linker};

use crate::containing_block::{ConstraintSpace, ContainingBlock};
use crate::context::LayoutContext;
use crate::fragment_tree::{
    ExtraPaintOp, FragmentAndLogicalRect, WasmGlyphInstance, WasmGlyphRun,
};
use crate::geom::{LogicalVec2, PhysicalPoint, PhysicalRect, PhysicalSize};
use crate::positioned::PositioningContext;
use crate::sizing::{ContentSizes, InlineContentSizesResult};
use crate::wasm_layout::formatting_context::WasmChildBox;

wasmtime::component::bindgen!({
    world: "layout-plugin",
    path: "wit/servo_layout.wit",
});

pub(crate) use exports::servo::layout::plugin::PluginManifest;
pub(crate) use servo::layout::fonts as wit_fonts;
pub(crate) use servo::layout::host_context as wit_host;
pub(crate) use servo::layout::types as wit_types;

/// Built-in `mathml-core.wasm` component fallback so MathML Core works out of the
/// box even when no external `SERVO_MATHML_WASM` path is specified.
static BUILTIN_MATHML_WASM: &[u8] = include_bytes!("../../../resources/wasm/mathml-core.wasm");

struct LoadedPlugin {
    component: Arc<Component>,
    manifest: PluginManifest,
}

static PLUGIN_LINKER: LazyLock<Linker<HostState>> = LazyLock::new(|| {
    let mut linker = Linker::new(&SERVO_WASM_ENGINE);
    LayoutPlugin::add_to_linker::<_, wasmtime::component::HasSelf<_>>(&mut linker, |state| state)
        .expect("failed to link servo:layout host interfaces");
    linker
});

static DEFAULT_PLUGIN: LazyLock<Option<LoadedPlugin>> = LazyLock::new(|| {
    let component = load_default_component()?;
    let mut store = Store::new(&SERVO_WASM_ENGINE, HostState::empty());
    let instance = LayoutPlugin::instantiate(&mut store, &component, &PLUGIN_LINKER)
        .map_err(|e| log::error!("[Wasm Layout] instantiate failed: {e}"))
        .ok()?;
    let manifest = instance
        .servo_layout_plugin()
        .call_register(&mut store)
        .map_err(|e| log::error!("[Wasm Layout] register() trapped: {e}"))
        .ok()?;
    Some(LoadedPlugin {
        component,
        manifest,
    })
});

fn load_default_component() -> Option<Arc<Component>> {
    if let Ok(path) = std::env::var("SERVO_MATHML_WASM") {
        if let Ok(comp) = COMPONENT_REGISTRY.get_or_load_file(&path) {
            return Some(comp);
        }
    }
    let rel = PathBuf::from("resources/wasm/mathml-core.wasm");
    if rel.exists() {
        if let Ok(comp) = COMPONENT_REGISTRY.get_or_load_file(&rel) {
            return Some(comp);
        }
    }
    COMPONENT_REGISTRY
        .get_or_load_binary("builtin://mathml-core.wasm", BUILTIN_MATHML_WASM)
        .map_err(|e| log::error!("[Wasm Layout] failed to compile built-in mathml-core.wasm: {e}"))
        .ok()
}

/// Returns true if a loaded Wasm layout plugin claims `namespace`.
pub(crate) fn plugin_claims_namespace(namespace: &str) -> bool {
    DEFAULT_PLUGIN
        .as_ref()
        .is_some_and(|p| p.manifest.namespaces.iter().any(|ns| ns == namespace))
}

/// Returns the list of layout-relevant attribute names declared by the active plugin.
pub(crate) fn plugin_layout_attributes() -> &'static [String] {
    DEFAULT_PLUGIN
        .as_ref()
        .map(|p| p.manifest.layout_attributes.as_slice())
        .unwrap_or(&[])
}

/// Returns any UA stylesheet provided by the active Wasm layout plugin (e.g. `mathml.css`).
pub(crate) fn plugin_ua_stylesheet() -> Option<&'static str> {
    DEFAULT_PLUGIN
        .as_ref()
        .and_then(|p| p.manifest.ua_stylesheet.as_deref())
}

/// Returns true if `tag` was declared as a leaf token tag in the plugin manifest.
pub(crate) fn plugin_is_leaf_tag(tag: &str) -> bool {
    DEFAULT_PLUGIN
        .as_ref()
        .is_some_and(|p| p.manifest.leaf_tags.iter().any(|t| t == tag))
}

/// Per-call child layout output retained on the host side while the guest computes placements.
pub(crate) struct ChildLayoutOutput {
    pub fragments: Vec<FragmentAndLogicalRect>,
    pub metrics: wit_types::BoxMetrics,
}

/// Scoped host state active strictly for the duration of a single Wasm call.
/// All raw pointers are cleared by `ScopeGuard` before the call returns.
struct HostState {
    layout_context: *const LayoutContext<'static>,
    containing_block: *const ContainingBlock<'static>,
    positioning_context: *mut PositioningContext,
    current_style: *const ComputedValues,
    children: *const [WasmChildBox],
    child_outputs: Vec<Option<ChildLayoutOutput>>,
    fonts_by_id: FxHashMap<u64, FontRef>,
}

// Safety: HostState is only ever accessed from its owning thread-local Store
// during a synchronous call on the same Rayon worker thread.
unsafe impl Send for HostState {}

impl HostState {
    fn empty() -> Self {
        Self {
            layout_context: std::ptr::null(),
            containing_block: std::ptr::null(),
            positioning_context: std::ptr::null_mut(),
            current_style: std::ptr::null(),
            children: &[],
            child_outputs: Vec::new(),
            fonts_by_id: FxHashMap::default(),
        }
    }

    fn clear(&mut self) {
        self.layout_context = std::ptr::null();
        self.containing_block = std::ptr::null();
        self.positioning_context = std::ptr::null_mut();
        self.current_style = std::ptr::null();
        self.children = &[];
        self.child_outputs.clear();
        self.fonts_by_id.clear();
    }

    /// Compute a globally stable font identity for `(font_face, pt_size)` so guest
    /// OpenType table caches (`read-table`) remain sound across calls and webfont loads.
    fn register_font(&mut self, font: FontRef) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = rustc_hash::FxHasher::default();
        font.identifier().hash(&mut hasher);
        font.descriptor.pt_size.hash(&mut hasher);
        let id = match hasher.finish() {
            0 => 1,
            v => v,
        };
        self.fonts_by_id.insert(id, font);
        id
    }

    fn font_for_style(&mut self, style: &ComputedValues) -> u64 {
        if self.layout_context.is_null() {
            return 0;
        }
        let ctx = unsafe { &*self.layout_context };
        let group = ctx.font_context.font_group(style.clone_font());
        if let Some(font) = group.first(&ctx.font_context) {
            self.register_font(font)
        } else {
            0
        }
    }

    fn children_slice(&self) -> &[WasmChildBox] {
        if self.children.is_null() {
            &[]
        } else {
            unsafe { &*self.children }
        }
    }
}

impl wit_types::Host for HostState {}

impl wit_fonts::Host for HostState {
    fn line_metrics(
        &mut self,
        font_id: u64,
        _font_size: wit_types::Au,
    ) -> Option<wit_fonts::FontLineMetrics> {
        let font = self.fonts_by_id.get(&font_id)?;
        let m = font.metrics(FontMetricsType::Horizontal);
        Some(wit_fonts::FontLineMetrics {
            ascent: m.ascent.0,
            descent: m.descent.0,
            x_height: m.x_height.0,
            units_per_em: font.units_per_em(),
        })
    }

    fn map_char(&mut self, font_id: u64, ch: char) -> Option<u32> {
        let font = self.fonts_by_id.get(&font_id)?;
        font.map_char_to_glyph(ch)
    }

    fn get_glyph_extents(
        &mut self,
        font_id: u64,
        font_size: wit_types::Au,
        glyph_id: u32,
    ) -> Option<wit_fonts::GlyphExtents> {
        let font = self.fonts_by_id.get(&font_id)?;
        let (advance, ascent, descent, x_bearing, width) =
            font.glyph_extents_by_id(glyph_id, Au(font_size))?;
        Some(wit_fonts::GlyphExtents {
            advance: advance.0,
            ascent: ascent.0,
            descent: descent.0,
            x_bearing: x_bearing.0,
            width: width.0,
        })
    }

    fn read_table(&mut self, font_id: u64, tag: u32) -> Option<Vec<u8>> {
        let font = self.fonts_by_id.get(&font_id)?;
        font.read_table_bytes(tag)
    }
}

impl wit_host::Host for HostState {
    fn child_info(&mut self, child_index: u32) -> wit_types::NodeInfo {
        let idx = child_index as usize;
        let child_ptr = match self.children_slice().get(idx) {
            Some(c) => c as *const WasmChildBox,
            None => return formatting_context::empty_node_info(),
        };
        let child = unsafe { &*child_ptr };
        let font_id = child.with_style(|s| self.font_for_style(s));
        child.to_node_info(font_id)
    }

    fn child_intrinsic_sizes(&mut self, child_index: u32) -> wit_types::IntrinsicSizes {
        let idx = child_index as usize;
        let children = self.children_slice();
        let Some(child) = children.get(idx) else {
            return wit_types::IntrinsicSizes {
                min_content: 0,
                max_content: 0,
            };
        };
        if self.layout_context.is_null() || self.current_style.is_null() {
            return wit_types::IntrinsicSizes {
                min_content: 0,
                max_content: 0,
            };
        }
        let ctx = unsafe { &*self.layout_context };
        let style = unsafe { &*self.current_style };
        let cs = ConstraintSpace::new(crate::sizing::SizeConstraint::default(), style, None);
        let res = child.inline_content_sizes(ctx, &cs);
        wit_types::IntrinsicSizes {
            min_content: res.sizes.min_content.0,
            max_content: res.sizes.max_content.0,
        }
    }

    fn child_layout(
        &mut self,
        child_index: u32,
        constraint: wit_types::LayoutConstraint,
    ) -> wit_types::BoxMetrics {
        let idx = child_index as usize;
        let child_ptr = match self.children_slice().get(idx) {
            Some(c) => c as *const WasmChildBox,
            None => return formatting_context::empty_box_metrics(),
        };
        if self.layout_context.is_null()
            || self.containing_block.is_null()
            || self.positioning_context.is_null()
            || self.current_style.is_null()
        {
            return formatting_context::empty_box_metrics();
        }
        let child = unsafe { &*child_ptr };
        let ctx = unsafe { &*self.layout_context };
        let cb = unsafe { &*self.containing_block };
        let pos = unsafe { &mut *self.positioning_context };
        let parent_style = unsafe { &*self.current_style };

        let out = child.layout_for_wasm_parent(ctx, pos, cb, parent_style, &constraint);
        let metrics = out.metrics.clone();
        if idx < self.child_outputs.len() {
            self.child_outputs[idx] = Some(out);
        }
        metrics
    }

    fn child_query_custom(&mut self, child_index: u32, query: Vec<u8>) -> Option<Vec<u8>> {
        let idx = child_index as usize;
        let children = self.children_slice();
        let child = children.get(idx)?;
        if self.layout_context.is_null() {
            return None;
        }
        let ctx = unsafe { &*self.layout_context };
        child.query_custom(ctx, &query)
    }

    fn resolve_length_percentage(
        &mut self,
        value: String,
        percentage_basis: wit_types::Au,
    ) -> Option<wit_types::Au> {
        if self.layout_context.is_null() || self.current_style.is_null() {
            return None;
        }
        let ctx = unsafe { &*self.layout_context };
        let style = unsafe { &*self.current_style };
        resolve_css_length_percentage(&ctx.style_context, style, &value, Au(percentage_basis))
            .map(|au| au.0)
    }
}

fn resolve_css_length_percentage(
    _style_context: &SharedStyleContext,
    style: &ComputedValues,
    value: &str,
    percentage_basis: Au,
) -> Option<Au> {
    let s = value.trim();
    if s.is_empty() {
        return None;
    }
    let em_px = style.get_font().font_size.computed_size().px();
    // Split numeric prefix from unit suffix
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut has_digit = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        has_digit = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_digit = true;
            i += 1;
        }
    }
    if !has_digit {
        return None;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let save = i;
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            i = save;
        }
    }
    let num: f32 = s[..i].parse().ok()?;
    let unit = s[i..].trim().to_ascii_lowercase();
    let px = match unit.as_str() {
        "" => {
            if num == 0.0 {
                0.0
            } else {
                return None;
            }
        },
        "px" => num,
        "em" => num * em_px,
        "ex" => num * em_px * 0.5,
        "ch" => num * em_px * 0.5,
        "rem" => num * 16.0,
        "pt" => num * (96.0 / 72.0),
        "pc" => num * 16.0,
        "in" => num * 96.0,
        "cm" => num * (96.0 / 2.54),
        "mm" => num * (96.0 / 25.4),
        "q" => num * (96.0 / 101.6),
        "%" => return Some(Au::from_f32_px(percentage_basis.to_f32_px() * (num / 100.0))),
        _ => return None,
    };
    Some(Au::from_f32_px(px))
}

thread_local! {
    /// Per-Rayon-worker pool of `(Store, LayoutPlugin)` instances to allow safe
    /// re-entrant nested Wasm layout without locks or per-frame instantiation.
    static INSTANCE_POOL: RefCell<Vec<(Store<HostState>, LayoutPlugin)>> = const { RefCell::new(Vec::new()) };
}

fn acquire_instance() -> Option<(Store<HostState>, LayoutPlugin)> {
    if let Some(pair) = INSTANCE_POOL.with(|pool| pool.borrow_mut().pop()) {
        return Some(pair);
    }
    let loaded = DEFAULT_PLUGIN.as_ref()?;
    let mut store = Store::new(&SERVO_WASM_ENGINE, HostState::empty());
    let instance = LayoutPlugin::instantiate(&mut store, &loaded.component, &PLUGIN_LINKER)
        .map_err(|e| log::error!("[Wasm Layout] thread instantiate failed: {e}"))
        .ok()?;
    Some((store, instance))
}

fn release_instance(mut pair: (Store<HostState>, LayoutPlugin)) {
    pair.0.data_mut().clear();
    INSTANCE_POOL.with(|pool| pool.borrow_mut().push(pair));
}

/// Run a guest `query-custom` call.
pub(crate) fn run_query_custom(
    layout_context: &LayoutContext,
    style: &ComputedValues,
    node_builder: impl FnOnce(u64) -> wit_types::NodeInfo,
    children: &[WasmChildBox],
    query: &[u8],
) -> Option<Vec<u8>> {
    let mut pair = acquire_instance()?;
    let (store, instance) = &mut pair;
    {
        let state = store.data_mut();
        state.layout_context = layout_context as *const LayoutContext<'_> as *const LayoutContext<'static>;
        state.current_style = style as *const ComputedValues;
        state.children = children as *const [WasmChildBox];
    }
    let font_id = store.data_mut().font_for_style(style);
    let node_info = node_builder(font_id);
    let result = instance
        .servo_layout_plugin()
        .call_query_custom(store, &node_info, children.len() as u32, query)
        .ok()
        .flatten();
    release_instance(pair);
    result
}

/// Run a guest `compute-intrinsic-sizes` call.
pub(crate) fn run_intrinsic_sizes(
    layout_context: &LayoutContext,
    style: &ComputedValues,
    node_builder: impl FnOnce(u64) -> wit_types::NodeInfo,
    children: &[WasmChildBox],
) -> InlineContentSizesResult {
    let Some(mut pair) = acquire_instance() else {
        return InlineContentSizesResult {
            sizes: ContentSizes::zero(),
            depends_on_block_constraints: false,
        };
    };
    let (store, instance) = &mut pair;
    {
        let state = store.data_mut();
        state.layout_context = layout_context as *const LayoutContext<'_> as *const LayoutContext<'static>;
        state.current_style = style as *const ComputedValues;
        state.children = children as *const [WasmChildBox];
    }
    let font_id = store.data_mut().font_for_style(style);
    let node_info = node_builder(font_id);
    let res = instance
        .servo_layout_plugin()
        .call_compute_intrinsic_sizes(store, &node_info, children.len() as u32)
        .map(|s| InlineContentSizesResult {
            sizes: ContentSizes {
                min_content: Au(s.min_content).max(Au::zero()),
                max_content: Au(s.max_content).max(Au::zero()),
            },
            depends_on_block_constraints: false,
        })
        .unwrap_or(InlineContentSizesResult {
            sizes: ContentSizes::zero(),
            depends_on_block_constraints: false,
        });
    release_instance(pair);
    res
}

pub(crate) struct WasmLayoutCallOutput {
    pub metrics: wit_types::BoxMetrics,
    pub child_fragments: Vec<FragmentAndLogicalRect>,
    pub paint_ops: Vec<ExtraPaintOp>,
}

/// Run a guest `layout` call and materialize translated child fragments & WebRender paint ops.
pub(crate) fn run_layout(
    layout_context: &LayoutContext,
    positioning_context: &mut PositioningContext,
    containing_block: &ContainingBlock,
    style: &ComputedValues,
    node_builder: impl FnOnce(u64) -> wit_types::NodeInfo,
    children: &[WasmChildBox],
    constraint: &wit_types::LayoutConstraint,
) -> Option<WasmLayoutCallOutput> {
    let mut pair = acquire_instance()?;
    let (store, instance) = &mut pair;
    {
        let state = store.data_mut();
        state.layout_context = layout_context as *const LayoutContext<'_> as *const LayoutContext<'static>;
        state.containing_block = containing_block as *const ContainingBlock<'_> as *const ContainingBlock<'static>;
        state.positioning_context = positioning_context as *mut PositioningContext;
        state.current_style = style as *const ComputedValues;
        state.children = children as *const [WasmChildBox];
        state.child_outputs = (0..children.len()).map(|_| None).collect();
    }
    let font_id = store.data_mut().font_for_style(style);
    let node_info = node_builder(font_id);
    let out = instance
        .servo_layout_plugin()
        .call_layout(&mut *store, &node_info, children.len() as u32, constraint)
        .map_err(|e| log::error!("[Wasm Layout] layout() trapped: {e}"))
        .ok();

    let Some(out) = out else {
        release_instance(pair);
        return None;
    };

    let state = store.data_mut();
    let mut child_fragments = Vec::new();
    if !out.replace_children {
        for placement in &out.placements {
            let idx = placement.child_index as usize;
            if let Some(Some(mut child_out)) = state.child_outputs.get_mut(idx).map(Option::take) {
                let offset = LogicalVec2 {
                    inline: Au(placement.offset.x),
                    block: Au(placement.offset.y),
                };
                for frag in &mut child_out.fragments {
                    frag.logical_rect.start_corner += offset;
                }
                child_fragments.extend(child_out.fragments);
            }
        }
    }

    let mut paint_ops = Vec::with_capacity(out.paint_ops.len());
    for op in out.paint_ops {
        match op {
            wit_types::PaintOp::ForegroundRect(r) => {
                paint_ops.push(ExtraPaintOp::ForegroundRect(PhysicalRect::new(
                    PhysicalPoint::new(Au(r.x), Au(r.y)),
                    PhysicalSize::new(Au(r.width), Au(r.height)),
                )));
            },
            wit_types::PaintOp::GlyphRun(run) => {
                if let Some(font) = state.fonts_by_id.get(&run.font_id) {
                    let font_key = font.key(layout_context.painter_id, &layout_context.font_context);
                    let glyphs = run
                        .glyphs
                        .into_iter()
                        .map(|g| WasmGlyphInstance {
                            glyph_id: g.glyph_id,
                            x_offset: Au(g.x),
                            y_offset: Au(g.y),
                        })
                        .collect();
                    paint_ops.push(ExtraPaintOp::GlyphRun(WasmGlyphRun {
                        font_key,
                        glyphs,
                        origin: PhysicalPoint::new(Au(run.origin.x), Au(run.origin.y)),
                        bounds: PhysicalRect::new(
                            PhysicalPoint::new(Au(run.bounds.x), Au(run.bounds.y)),
                            PhysicalSize::new(Au(run.bounds.width), Au(run.bounds.height)),
                        ),
                    }));
                }
            },
        }
    }

    let metrics = out.metrics;
    release_instance(pair);
    Some(WasmLayoutCallOutput {
        metrics,
        child_fragments,
        paint_ops,
    })
}
