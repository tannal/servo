/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! `WasmFormattingContext` — generic Servo formatting context backed by any
//! `servo:layout@0.2.0` WebAssembly Component plugin (e.g. `mathml-core.wasm`).

use std::sync::Arc;

use app_units::Au;
use layout_api::{LayoutElement, LayoutNode};
use malloc_size_of_derive::MallocSizeOf;
use script::layout_dom::ServoLayoutNode;
use servo_arc::Arc as ServoArc;
use style::Zero;
use style::context::SharedStyleContext;
use style::dom::NodeInfo;
use style::properties::ComputedValues;
use style::values::computed::font::MathStyle;
use style::values::specified::text::TextTransformCase;
use web_atoms::{LocalName, ns};

use crate::cell::ArcRefCell;
use crate::context::LayoutContext;
use crate::dom::{BoxSlot, LayoutBox, WeakLayoutBox};
use crate::dom_traversal::{
    BoxTreeString, Contents, NodeAndStyleInfo, NonReplacedContents, TraversalHandler,
};
use crate::containing_block::{ConstraintSpace, ContainingBlock};
use crate::flow::IndependentFloatOrAtomicLayoutResult;
use crate::formatting_contexts::{Baselines, IndependentFormattingContext};
use crate::fragment_tree::{
    BoxFragment, CollapsedBlockMargins, Fragment, FragmentAndLogicalRect, FragmentChildren,
    PhysicalBoxSides,
};
use crate::geom::{LogicalRect, LogicalSides, LogicalVec2};
use crate::layout_box_base::{IndependentFormattingContextLayoutResult, LayoutBoxBase};
use crate::positioned::{PositioningContext, PositioningContextLength};
use crate::sizing::{InlineContentSizesResult, SizeConstraint};
use crate::style_ext::{ComputedValuesExt, DisplayGeneratingBox, DisplayInside, LayoutStyle};
use crate::wasm_layout::{self, ChildLayoutOutput, wit_types};
use crate::PropagatedBoxTreeData;

pub(crate) fn empty_node_info() -> wit_types::NodeInfo {
    wit_types::NodeInfo {
        namespace: String::new(),
        tag: String::new(),
        text: None,
        attributes: Vec::new(),
        style: wit_types::StyleSnapshot {
            font_id: 0,
            font_size: 0,
            direction: wit_types::Direction::Ltr,
            pbm_padding: zero_edges(),
            pbm_border: zero_edges(),
            pbm_margin: zero_edges(),
            is_in_flow: true,
            math_style_compact: false,
            math_shift_compact: false,
            math_depth: 0,
            text_transform_math_auto: false,
        },
    }
}

pub(crate) fn empty_box_metrics() -> wit_types::BoxMetrics {
    wit_types::BoxMetrics {
        size: wit_types::Size {
            inline: 0,
            block: 0,
        },
        baseline: 0,
        ink_ascent: 0,
        ink_descent: 0,
        custom_metrics: None,
    }
}

#[inline]
fn zero_edges() -> wit_types::Edges {
    wit_types::Edges {
        inline_start: 0,
        inline_end: 0,
        block_start: 0,
        block_end: 0,
    }
}

fn style_to_snapshot(style: &ComputedValues, font_id: u64) -> wit_types::StyleSnapshot {
    let font = style.get_font();
    let font_size = Au::from_f32_px(font.font_size.computed_size().px()).0;
    let direction = if style.writing_mode.is_bidi_ltr() {
        wit_types::Direction::Ltr
    } else {
        wit_types::Direction::Rtl
    };
    let cs = ConstraintSpace::new(SizeConstraint::default(), style, None);
    let pbm = LayoutStyle::Default(style)
        .content_box_sizes_and_padding_border_margin(&(&cs).into())
        .pbm;
    let to_edges = |s: LogicalSides<Au>| wit_types::Edges {
        inline_start: s.inline_start.0,
        inline_end: s.inline_end.0,
        block_start: s.block_start.0,
        block_end: s.block_end.0,
    };
    let margin = pbm.margin.auto_is(Au::zero);

    wit_types::StyleSnapshot {
        font_id,
        font_size,
        direction,
        pbm_padding: to_edges(pbm.padding),
        pbm_border: to_edges(pbm.border),
        pbm_margin: to_edges(margin),
        is_in_flow: !style.get_box().position.is_absolutely_positioned(),
        math_style_compact: font.math_style == MathStyle::Compact,
        math_shift_compact: false,
        math_depth: font.math_depth,
        text_transform_math_auto: style.get_inherited_text().text_transform.case()
            == TextTransformCase::MathAuto,
    }
}

fn extract_node_metadata(
    info: &NodeAndStyleInfo,
) -> (String, String, Vec<(String, String)>, Option<String>) {
    let Some(el) = info.node.as_element() else {
        return (String::new(), String::new(), Vec::new(), None);
    };
    let namespace = AsRef::<str>::as_ref(el.namespace()).to_string();
    let tag = AsRef::<str>::as_ref(el.local_name()).to_string();
    let mut attributes = Vec::new();
    for attr_name in wasm_layout::plugin_layout_attributes() {
        let local = LocalName::from(attr_name.as_str());
        if let Some(val) = el.attribute_as_str(&ns!(), &local) {
            attributes.push((attr_name.clone(), val.to_string()));
        }
    }
    let mut text_buf = String::new();
    for child in info.node.dom_children() {
        if child.is_text_node() {
            text_buf.push_str(&child.text_content());
        }
    }
    let text = (!text_buf.is_empty()).then_some(text_buf);
    (namespace, tag, attributes, text)
}

#[derive(Debug, MallocSizeOf)]
pub(crate) enum WasmChildBox {
    Wasm(ArcRefCell<WasmFormattingContext>),
    Native(ArcRefCell<IndependentFormattingContext>),
}

impl WasmChildBox {
    pub(crate) fn with_style<T>(&self, f: impl FnOnce(&ComputedValues) -> T) -> T {
        match self {
            Self::Wasm(w) => f(&w.borrow().base.style),
            Self::Native(n) => f(&n.borrow().base.style),
        }
    }

    pub(crate) fn to_node_info(&self, font_id: u64) -> wit_types::NodeInfo {
        match self {
            Self::Wasm(w) => w.borrow().to_node_info(font_id),
            Self::Native(n) => {
                let n = n.borrow();
                wit_types::NodeInfo {
                    namespace: String::new(),
                    tag: String::new(),
                    text: None,
                    attributes: Vec::new(),
                    style: style_to_snapshot(&n.base.style, font_id),
                }
            },
        }
    }

    pub(crate) fn attached_to_tree(&self, layout_box: WeakLayoutBox) {
        match self {
            Self::Wasm(w) => w.borrow().attached_to_tree(layout_box),
            Self::Native(n) => n.borrow().attached_to_tree(layout_box),
        }
    }

    pub(crate) fn subtree_size(&self) -> usize {
        match self {
            Self::Wasm(w) => w.borrow().subtree_size(),
            Self::Native(n) => n.borrow().subtree_size(),
        }
    }

    pub(crate) fn inline_content_sizes(
        &self,
        layout_context: &LayoutContext,
        constraint_space: &ConstraintSpace,
    ) -> InlineContentSizesResult {
        match self {
            Self::Wasm(w) => w
                .borrow()
                .compute_inline_content_sizes(layout_context, constraint_space),
            Self::Native(n) => n.borrow().outer_inline_content_sizes(
                layout_context,
                &constraint_space.into(),
                &LogicalVec2::zero(),
                false,
                false,
            ),
        }
    }

    pub(crate) fn query_custom(
        &self,
        layout_context: &LayoutContext,
        query: &[u8],
    ) -> Option<Vec<u8>> {
        match self {
            Self::Wasm(w) => w.borrow().query_custom(layout_context, query),
            Self::Native(_) => None,
        }
    }

    pub(crate) fn layout_for_wasm_parent(
        &self,
        layout_context: &LayoutContext,
        positioning_context: &mut PositioningContext,
        containing_block: &ContainingBlock,
        parent_style: &ComputedValues,
        constraint: &wit_types::LayoutConstraint,
    ) -> ChildLayoutOutput {
        match self {
            Self::Wasm(w) => w.borrow().layout_with_constraint(
                layout_context,
                positioning_context,
                containing_block,
                constraint,
            ),
            Self::Native(n) => {
                let n = n.borrow();
                let mut child_pos = PositioningContext::default();
                let IndependentFloatOrAtomicLayoutResult {
                    mut fragment,
                    baselines,
                    pbm_sums,
                } = n.layout_float_or_atomic_inline(
                    layout_context,
                    &mut child_pos,
                    containing_block,
                );
                let writing_mode = containing_block.style.writing_mode;
                let content_size = fragment.logical_rect.size;
                let baseline = baselines.first.unwrap_or(content_size.block);
                let total_inline = content_size.inline + pbm_sums.inline_sum();
                let total_block = content_size.block + pbm_sums.block_sum();
                let total_baseline = baseline + pbm_sums.block_start;

                fragment.logical_rect.start_corner += pbm_sums.start_offset();
                if fragment
                    .fragment
                    .style()
                    .establishes_containing_block_for_absolute_descendants(
                        fragment.fragment.base.flags,
                    )
                {
                    child_pos.layout_collected_children(layout_context, &mut fragment.fragment);
                }
                let child_logical_rect = fragment.logical_rect;
                let frag = FragmentAndLogicalRect::new(
                    Fragment::Box(Arc::new(fragment.fragment)),
                    child_logical_rect,
                );
                child_pos.adjust_static_position_of_hoisted_fragments(
                    &child_logical_rect,
                    writing_mode,
                    PositioningContextLength::zero(),
                );
                positioning_context.append(child_pos);

                let _ = parent_style;
                ChildLayoutOutput {
                    fragments: vec![frag],
                    metrics: wit_types::BoxMetrics {
                        size: wit_types::Size {
                            inline: total_inline.0,
                            block: total_block.0,
                        },
                        baseline: total_baseline.0,
                        ink_ascent: total_baseline.0,
                        ink_descent: (total_block - total_baseline).0,
                        custom_metrics: None,
                    },
                }
            },
        }
    }
}

struct WasmTraversalBuilder<'a> {
    context: &'a LayoutContext<'a>,
    propagated_data: PropagatedBoxTreeData,
    children: Vec<WasmChildBox>,
}

impl<'a, 'dom> TraversalHandler<'dom> for WasmTraversalBuilder<'a> {
    fn handle_text(&mut self, _info: &NodeAndStyleInfo<'dom>, _text: BoxTreeString) {}

    fn handle_element(
        &mut self,
        info: &NodeAndStyleInfo<'dom>,
        display: DisplayGeneratingBox,
        contents: Contents,
        box_slot: BoxSlot<'dom>,
    ) {
        let is_wasm = matches!(
            display,
            DisplayGeneratingBox::OutsideInside {
                inside: DisplayInside::Wasm,
                ..
            }
        );
        if is_wasm
            && let Contents::NonReplaced(non_replaced) = contents
        {
            let fc = ArcRefCell::new(WasmFormattingContext::construct(
                self.context,
                info,
                non_replaced,
                self.propagated_data,
            ));
            box_slot.set(LayoutBox::WasmLevel(fc.clone()));
            self.children.push(WasmChildBox::Wasm(fc));
            return;
        }

        let display_inside = match display {
            DisplayGeneratingBox::OutsideInside { inside, .. } => inside,
            DisplayGeneratingBox::LayoutInternal(_) => DisplayInside::Flow {
                is_list_item: false,
            },
        };
        let native_fc = ArcRefCell::new(IndependentFormattingContext::construct(
            self.context,
            info,
            display_inside,
            contents,
            self.propagated_data,
        ));

        // If this is a claimed-namespace non-Wasm box (like `<mtable>` with `display: inline-table`),
        // wrap it in a 1-child WasmFormattingContext so the plugin can adjust its baseline (e.g. math axis).
        let is_claimed_wrapper = info
            .node
            .as_element()
            .is_some_and(|el| wasm_layout::plugin_claims_namespace(AsRef::<str>::as_ref(el.namespace())));
        if is_claimed_wrapper {
            let (namespace, tag, attributes, text) = extract_node_metadata(info);
            let wrapper = ArcRefCell::new(WasmFormattingContext {
                base: LayoutBoxBase::new(info.into(), info.style.clone()),
                namespace,
                tag,
                attributes,
                text,
                children: vec![WasmChildBox::Native(native_fc)],
            });
            box_slot.set(LayoutBox::WasmLevel(wrapper.clone()));
            self.children.push(WasmChildBox::Wasm(wrapper));
        } else {
            box_slot.set(LayoutBox::WasmNative(native_fc.clone()));
            self.children.push(WasmChildBox::Native(native_fc));
        }
    }

    fn enter_display_contents(&mut self, _styles: crate::flow::inline::SharedInlineStyles) {}
    fn leave_display_contents(&mut self) {}
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct WasmFormattingContext {
    pub base: LayoutBoxBase,
    pub namespace: String,
    pub tag: String,
    pub attributes: Vec<(String, String)>,
    pub text: Option<String>,
    pub children: Vec<WasmChildBox>,
}

impl WasmFormattingContext {
    pub(crate) fn construct(
        context: &LayoutContext,
        info: &NodeAndStyleInfo,
        contents: NonReplacedContents,
        propagated_data: PropagatedBoxTreeData,
    ) -> Self {
        let base = LayoutBoxBase::new(info.into(), info.style.clone());
        let (namespace, tag, attributes, text) = extract_node_metadata(info);

        // Leaf token / operator elements declared by the plugin delegate their unstretched text
        // to a native Flow IFC child 0, allowing the Wasm plugin to either lay out the text
        // normally or replace it with custom paint ops (e.g. stretched glyphs).
        let is_leaf_token = wasm_layout::plugin_is_leaf_tag(&tag);
        let children = if is_leaf_token {
            let flow_fc = IndependentFormattingContext::construct(
                context,
                info,
                DisplayInside::Flow {
                    is_list_item: false,
                },
                Contents::NonReplaced(contents),
                propagated_data,
            );
            vec![WasmChildBox::Native(ArcRefCell::new(flow_fc))]
        } else {
            let mut builder = WasmTraversalBuilder {
                context,
                propagated_data,
                children: Vec::new(),
            };
            contents.traverse(context, info, &mut builder);
            builder.children
        };

        Self {
            base,
            namespace,
            tag,
            attributes,
            text,
            children,
        }
    }

    pub(crate) fn to_node_info(&self, font_id: u64) -> wit_types::NodeInfo {
        wit_types::NodeInfo {
            namespace: self.namespace.clone(),
            tag: self.tag.clone(),
            text: self.text.clone(),
            attributes: self.attributes.clone(),
            style: style_to_snapshot(&self.base.style, font_id),
        }
    }

    pub(crate) fn attached_to_tree(&self, layout_box: WeakLayoutBox) {
        for child in &self.children {
            child.attached_to_tree(layout_box.clone());
        }
    }

    pub(crate) fn subtree_size(&self) -> usize {
        1 + self.children.iter().map(|c| c.subtree_size()).sum::<usize>()
    }

    pub(crate) fn repair_style(
        &mut self,
        _context: &SharedStyleContext,
        node: &ServoLayoutNode,
        new_style: &ServoArc<ComputedValues>,
    ) {
        self.base.repair_style(new_style);
        if let Some(el) = node.as_element() {
            self.attributes.clear();
            for attr_name in wasm_layout::plugin_layout_attributes() {
                let local = LocalName::from(attr_name.as_str());
                if let Some(val) = el.attribute_as_str(&ns!(), &local) {
                    self.attributes.push((attr_name.clone(), val.to_string()));
                }
            }
        }
    }

    pub(crate) fn query_custom(
        &self,
        layout_context: &LayoutContext,
        query: &[u8],
    ) -> Option<Vec<u8>> {
        wasm_layout::run_query_custom(
            layout_context,
            &self.base.style,
            |font_id| self.to_node_info(font_id),
            &self.children,
            query,
        )
    }

    pub(crate) fn compute_inline_content_sizes(
        &self,
        layout_context: &LayoutContext,
        constraint_space: &ConstraintSpace,
    ) -> InlineContentSizesResult {
        self.base.cached_inline_content_sizes_with(constraint_space, || {
            wasm_layout::run_intrinsic_sizes(
                layout_context,
                &self.base.style,
                |font_id| self.to_node_info(font_id),
                &self.children,
            )
        })
    }

    pub(crate) fn layout_with_constraint(
        &self,
        layout_context: &LayoutContext,
        positioning_context: &mut PositioningContext,
        containing_block: &ContainingBlock,
        constraint: &wit_types::LayoutConstraint,
    ) -> ChildLayoutOutput {
        let style = &self.base.style;
        let pbm = LayoutStyle::Default(style)
            .content_box_sizes_and_padding_border_margin(&containing_block.into())
            .pbm;
        let margin = pbm.margin.auto_is(Au::zero);

        let Some(call_out) = wasm_layout::run_layout(
            layout_context,
            positioning_context,
            containing_block,
            style,
            |font_id| self.to_node_info(font_id),
            &self.children,
            constraint,
        ) else {
            return ChildLayoutOutput {
                fragments: Vec::new(),
                metrics: empty_box_metrics(),
            };
        };

        let content_size = LogicalVec2 {
            inline: Au(call_out.metrics.size.inline).max(Au::zero()),
            block: Au(call_out.metrics.size.block).max(Au::zero()),
        };
        let baseline = Au(call_out.metrics.baseline);
        let writing_mode = containing_block.style.writing_mode;
        let logical_rect = LogicalRect {
            start_corner: (pbm.padding + pbm.border + margin).start_offset(),
            size: content_size,
        };

        let mut box_frag = BoxFragment::new(
            self.base.base_fragment_info,
            style.clone(),
            FragmentChildren(call_out.child_fragments),
            content_size.to_physical_size(writing_mode),
            PhysicalBoxSides::from_pbm(&pbm, margin, writing_mode),
            None,
        )
        .with_baselines(Baselines {
            first: Some(baseline),
            last: Some(baseline),
        });
        box_frag
            .base
            .flags
            .insert(crate::fragment_tree::FragmentFlags::IS_CUSTOM_LAYOUT);
        if !call_out.paint_ops.is_empty() {
            box_frag = box_frag.with_extra_paint_ops(Some(call_out.paint_ops));
        }

        let frag = Fragment::Box(Arc::new(box_frag));
        self.base.clear_fragments();
        self.base.add_fragment(frag.clone());

        let total_inline = content_size.inline + pbm.padding_border_sums.inline + margin.inline_sum();
        let total_block = content_size.block + pbm.padding_border_sums.block + margin.block_sum();
        let block_start_offset = pbm.padding.block_start + pbm.border.block_start + margin.block_start;
        let total_baseline = baseline + block_start_offset;

        ChildLayoutOutput {
            fragments: vec![FragmentAndLogicalRect::new(frag, logical_rect)],
            metrics: wit_types::BoxMetrics {
                size: wit_types::Size {
                    inline: total_inline.0,
                    block: total_block.0,
                },
                baseline: total_baseline.0,
                ink_ascent: (Au(call_out.metrics.ink_ascent) + block_start_offset).0,
                ink_descent: (Au(call_out.metrics.ink_descent)
                    + pbm.padding.block_end
                    + pbm.border.block_end
                    + margin.block_end)
                    .0,
                custom_metrics: call_out.metrics.custom_metrics,
            },
        }
    }

    pub(crate) fn layout(
        &self,
        layout_context: &LayoutContext,
        positioning_context: &mut PositioningContext,
        containing_block: &ContainingBlock,
    ) -> IndependentFormattingContextLayoutResult {
        let constraint = wit_types::LayoutConstraint {
            available_inline: Some(containing_block.inline_size().0),
            available_block: containing_block.block_size().map(|b| b.0),
            custom_constraint: None,
        };
        let out = self.layout_with_constraint(
            layout_context,
            positioning_context,
            containing_block,
            &constraint,
        );
        let baseline = Au(out.metrics.baseline);
        IndependentFormattingContextLayoutResult {
            fragments: FragmentChildren(out.fragments),
            content_block_size: Au(out.metrics.size.block),
            content_inline_size_for_table: None,
            baselines: Baselines {
                first: Some(baseline),
                last: Some(baseline),
            },
            depends_on_block_constraints: true,
            specific_layout_info: None,
            collapsible_margins_in_children: CollapsedBlockMargins::zero(),
        }
    }
}
