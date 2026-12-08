/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Complete MathML Core layout algorithms implemented inside `mathml-core.wasm`
//! on top of the generic `servo:layout@0.2.0` WIT host interface.

use crate::math_table;
use crate::operator_dictionary::{
    OperatorDictionaryEntry, OperatorForm, is_inline_stretch_operator, lookup_operator,
};
use crate::protocol::{MathCustomMetrics, MathQuery, OperatorProps, StretchAxis, StretchTarget};
use crate::servo::layout::fonts;
use crate::servo::layout::host_context;
use crate::servo::layout::types::{
    BoxMetrics, ChildPlacement, Direction, GlyphRun, IntrinsicSizes, LayoutConstraint,
    LayoutOutput, NodeInfo, PaintOp, Point, Rect, Size,
};

#[derive(Clone, Copy)]
struct ChildBox(u32);

impl ChildBox {
    #[inline]
    fn info(self) -> NodeInfo {
        host_context::child_info(self.0)
    }

    #[inline]
    fn intrinsic_sizes(self) -> IntrinsicSizes {
        host_context::child_intrinsic_sizes(self.0)
    }

    #[inline]
    fn layout(self, constraint: &LayoutConstraint) -> BoxMetrics {
        host_context::child_layout(self.0, constraint)
    }

    #[inline]
    fn query_custom(self, query: &[u8]) -> Option<Vec<u8>> {
        host_context::child_query_custom(self.0, query)
    }
}

const RADICAL_SIGN: char = '\u{221A}';
const ONE_PX: i32 = 60; // 1 CSS px = 60 Au

#[inline]
fn attr<'a>(node: &'a NodeInfo, name: &str) -> Option<&'a str> {
    node.attributes
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

#[inline]
fn attr_bool(node: &NodeInfo, name: &str) -> Option<bool> {
    match attr(node, name)? {
        v if v.eq_ignore_ascii_case("true") => Some(true),
        v if v.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

#[inline]
fn default_constraint() -> LayoutConstraint {
    LayoutConstraint {
        available_inline: None,
        available_block: None,
        custom_constraint: None,
    }
}

#[inline]
fn constraint_with_stretch(target: StretchTarget) -> LayoutConstraint {
    LayoutConstraint {
        available_inline: None,
        available_block: None,
        custom_constraint: Some(target.encode()),
    }
}

#[inline]
fn pbm_inline_sum(node: &NodeInfo) -> i32 {
    let s = &node.style;
    s.pbm_padding.inline_start
        + s.pbm_padding.inline_end
        + s.pbm_border.inline_start
        + s.pbm_border.inline_end
        + s.pbm_margin.inline_start
        + s.pbm_margin.inline_end
}

#[inline]
fn is_grouping_tag(tag: &str) -> bool {
    matches!(
        tag,
        "mrow" | "math" | "mstyle" | "mphantom" | "merror" | "maction" | "semantics" | "msqrt"
    )
}

#[inline]
fn is_scripted_tag(tag: &str) -> bool {
    matches!(
        tag,
        "msub" | "msup" | "msubsup" | "mmultiscripts" | "munder" | "mover" | "munderover"
    )
}

#[inline]
fn single_char_of(text: Option<&str>) -> Option<char> {
    let s = text?.trim();
    let mut chars = s.chars();
    let first = chars.next()?;
    chars.next().is_none().then_some(first)
}

#[inline]
fn math_italic_transform(character: char) -> Option<char> {
    match character {
        'A'..='Z' => char::from_u32(0x1D434 + (character as u32 - 'A' as u32)),
        'h' => Some('\u{210E}'),
        'a'..='z' => char::from_u32(0x1D44E + (character as u32 - 'a' as u32)),
        '\u{0131}' => Some('\u{1D6A4}'),
        '\u{0237}' => Some('\u{1D6A5}'),
        '\u{0391}'..='\u{03A1}' => char::from_u32(0x1D6E2 + (character as u32 - 0x0391)),
        '\u{03F4}' => Some('\u{1D6F3}'),
        '\u{03A3}'..='\u{03A9}' => char::from_u32(0x1D6F4 + (character as u32 - 0x03A3)),
        '\u{2207}' => Some('\u{1D6FB}'),
        '\u{03B1}'..='\u{03C9}' => char::from_u32(0x1D6FC + (character as u32 - 0x03B1)),
        '\u{2202}' => Some('\u{1D715}'),
        '\u{03F5}' => Some('\u{1D716}'),
        '\u{03D1}' => Some('\u{1D717}'),
        '\u{03F0}' => Some('\u{1D718}'),
        '\u{03D5}' => Some('\u{1D719}'),
        '\u{03F1}' => Some('\u{1D71A}'),
        '\u{03D6}' => Some('\u{1D71B}'),
        _ => None,
    }
}

fn axis_height_for(node: &NodeInfo) -> i32 {
    let is_display = !node.style.math_style_compact;
    if let Some(c) = math_table::math_constants(node.style.font_id, node.style.font_size, is_display)
    {
        return c.axis_height;
    }
    if let Some(lm) = fonts::line_metrics(node.style.font_id, node.style.font_size) {
        return lm.x_height / 2;
    }
    node.style.font_size / 4
}

fn child_is_space_like(child: &ChildBox) -> bool {
    child
        .query_custom(&MathQuery::IsSpaceLike.encode())
        .is_some_and(|r| r.first().copied() == Some(1))
}

fn child_operator_props(child: &ChildBox, inferred: Option<OperatorForm>) -> Option<OperatorProps> {
    let bytes = child.query_custom(&MathQuery::OperatorProps(inferred).encode())?;
    OperatorProps::decode(&bytes)
}

fn compute_mo_properties(node: &NodeInfo, inferred_form: Option<OperatorForm>) -> OperatorProps {
    let text = node.text.as_deref().unwrap_or("").trim();
    let explicit_form = attr(node, "form").and_then(|f| match f.to_ascii_lowercase().as_str() {
        "prefix" => Some(OperatorForm::Prefix),
        "infix" => Some(OperatorForm::Infix),
        "postfix" => Some(OperatorForm::Postfix),
        _ => None,
    });
    let form = explicit_form
        .or(inferred_form)
        .unwrap_or(OperatorForm::Infix);
    let dict = lookup_operator(text, form);

    let font_size = node.style.font_size;
    let lspace = attr(node, "lspace")
        .and_then(|v| host_context::resolve_length_percentage(v, font_size))
        .map(|v| v.max(0))
        .unwrap_or_else(|| OperatorDictionaryEntry::space_to_au(dict.lspace_eighteenths, font_size));
    let rspace = attr(node, "rspace")
        .and_then(|v| host_context::resolve_length_percentage(v, font_size))
        .map(|v| v.max(0))
        .unwrap_or_else(|| OperatorDictionaryEntry::space_to_au(dict.rspace_eighteenths, font_size));

    let stretch_axis = match single_char_of(Some(text)) {
        Some(ch) if is_inline_stretch_operator(ch) => StretchAxis::Inline,
        _ => StretchAxis::Block,
    };

    OperatorProps {
        stretch_axis,
        stretchy: attr_bool(node, "stretchy").unwrap_or(dict.stretchy),
        largeop: attr_bool(node, "largeop").unwrap_or(dict.largeop),
        movablelimits: attr_bool(node, "movablelimits").unwrap_or(dict.movablelimits),
        accent: attr_bool(node, "accent").unwrap_or(dict.accent),
        lspace,
        rspace,
    }
}

/// MathML Core §3.2.4.1 embellished operator index for grouping/mpadded/first-child containers.
fn embellished_operator_index(node: &NodeInfo, children: &[&ChildBox]) -> Option<usize> {
    if is_scripted_tag(&node.tag) || node.tag == "mfrac" {
        return children.iter().enumerate().find_map(|(i, c)| {
            c.info()
                .style
                .is_in_flow
                .then(|| child_operator_props(c, None).map(|_| i))
                .flatten()
        });
    }
    if is_grouping_tag(&node.tag) || node.tag == "mpadded" {
        let mut found = None;
        for (i, c) in children.iter().enumerate() {
            if !c.info().style.is_in_flow || child_is_space_like(c) {
                continue;
            }
            if found.is_some() || child_operator_props(c, None).is_none() {
                return None;
            }
            found = Some(i);
        }
        return found;
    }
    None
}

/// Infer Prefix/Infix/Postfix form for each child in a grouping row per MathML Core §3.2.4.1.
fn infer_row_forms(children: &[&ChildBox]) -> Vec<Option<OperatorForm>> {
    let in_flow_non_space: Vec<usize> = children
        .iter()
        .enumerate()
        .filter(|(_, c)| c.info().style.is_in_flow && !child_is_space_like(c))
        .map(|(i, _)| i)
        .collect();
    let mut forms = vec![None; children.len()];
    if in_flow_non_space.len() <= 1 {
        for &i in &in_flow_non_space {
            forms[i] = Some(OperatorForm::Infix);
        }
    } else {
        let first = in_flow_non_space[0];
        let last = *in_flow_non_space.last().unwrap();
        for &i in &in_flow_non_space {
            forms[i] = Some(if i == first {
                OperatorForm::Prefix
            } else if i == last {
                OperatorForm::Postfix
            } else {
                OperatorForm::Infix
            });
        }
    }
    forms
}

/// Pre-layout structural queries (`IsSpaceLike` / `OperatorProps`).
pub fn query_custom(node: &NodeInfo, child_count: u32, query: &[u8]) -> Option<Vec<u8>> {
    let boxes: Vec<ChildBox> = (0..child_count).map(ChildBox).collect();
    let children: Vec<&ChildBox> = boxes.iter().collect();
    match MathQuery::decode(query)? {
        MathQuery::IsSpaceLike => {
            let space_like = match node.tag.as_str() {
                "mspace" | "mtext" => true,
                tag if is_grouping_tag(tag) || tag == "mpadded" => children
                    .iter()
                    .all(|c| !c.info().style.is_in_flow || child_is_space_like(c)),
                _ => false,
            };
            Some(vec![u8::from(space_like)])
        },
        MathQuery::OperatorProps(inferred) => {
            if node.tag == "mo" {
                return Some(compute_mo_properties(node, inferred).encode());
            }
            let idx = embellished_operator_index(node, &children)?;
            let props = child_operator_props(children[idx], inferred)?;
            Some(props.encode())
        },
    }
}

/// Compute intrinsic min-content / max-content inline sizes.
pub fn intrinsic_sizes(node: &NodeInfo, child_count: u32) -> IntrinsicSizes {
    let boxes: Vec<ChildBox> = (0..child_count).map(ChildBox).collect();
    let children_vec: Vec<&ChildBox> = boxes.iter().collect();
    let children = children_vec.as_slice();
    let extra = pbm_inline_sum(node);
    let content = match node.tag.as_str() {
        "mspace" => {
            let w = attr(node, "width")
                .and_then(|v| host_context::resolve_length_percentage(v, 0))
                .unwrap_or(0)
                .max(0);
            IntrinsicSizes {
                min_content: w,
                max_content: w,
            }
        },
        "mfrac" => {
            let in_flow: Vec<&ChildBox> = children
                .iter()
                .copied()
                .filter(|c| c.info().style.is_in_flow)
                .collect();
            if in_flow.len() == 2 {
                let n = in_flow[0].intrinsic_sizes();
                let d = in_flow[1].intrinsic_sizes();
                IntrinsicSizes {
                    min_content: n.min_content.max(d.min_content),
                    max_content: n.max_content.max(d.max_content),
                }
            } else {
                row_intrinsic_sizes(node, children)
            }
        },
        "msqrt" | "mroot" => {
            let in_flow: Vec<&ChildBox> = children
                .iter()
                .copied()
                .filter(|c| c.info().style.is_in_flow)
                .collect();
            let surd_w = math_table::stretch_glyph(
                node.style.font_id,
                node.style.font_size,
                RADICAL_SIGN,
                true,
                node.style.font_size,
            )
            .map(|s| s.inline_size)
            .unwrap_or(node.style.font_size / 2);
            if node.tag == "mroot" && in_flow.len() == 2 {
                let b = in_flow[0].intrinsic_sizes();
                let idx = in_flow[1].intrinsic_sizes();
                IntrinsicSizes {
                    min_content: b.min_content + surd_w + idx.min_content,
                    max_content: b.max_content + surd_w + idx.max_content,
                }
            } else {
                let row = row_intrinsic_sizes(node, children);
                IntrinsicSizes {
                    min_content: row.min_content + surd_w,
                    max_content: row.max_content + surd_w,
                }
            }
        },
        "munder" | "mover" | "munderover" => {
            let mut min_w = 0i32;
            let mut max_w = 0i32;
            for c in children {
                if !c.info().style.is_in_flow {
                    continue;
                }
                let s = c.intrinsic_sizes();
                min_w = min_w.max(s.min_content);
                max_w = max_w.max(s.max_content);
            }
            IntrinsicSizes {
                min_content: min_w,
                max_content: max_w,
            }
        },
        "mpadded" => {
            let row = row_intrinsic_sizes(node, children);
            let w_min = attr(node, "width")
                .and_then(|v| host_context::resolve_length_percentage(v, row.min_content))
                .map(|v| v.max(0))
                .unwrap_or(row.min_content);
            let w_max = attr(node, "width")
                .and_then(|v| host_context::resolve_length_percentage(v, row.max_content))
                .map(|v| v.max(0))
                .unwrap_or(row.max_content);
            IntrinsicSizes {
                min_content: w_min,
                max_content: w_max,
            }
        },
        _ => row_intrinsic_sizes(node, children),
    };
    IntrinsicSizes {
        min_content: (content.min_content + extra).max(0),
        max_content: (content.max_content + extra).max(0),
    }
}

fn row_intrinsic_sizes(node: &NodeInfo, children: &[&ChildBox]) -> IntrinsicSizes {
    let apply_spacing = embellished_operator_index(node, children).is_none();
    let forms = infer_row_forms(children);
    let mut min_w = 0i32;
    let mut max_w = 0i32;
    for (i, c) in children.iter().enumerate() {
        if !c.info().style.is_in_flow {
            continue;
        }
        let s = c.intrinsic_sizes();
        let sp = if apply_spacing {
            child_operator_props(c, forms[i]).map_or(0, |p| p.lspace + p.rspace)
        } else {
            0
        };
        min_w += s.min_content + sp;
        max_w += s.max_content + sp;
    }
    IntrinsicSizes {
        min_content: min_w,
        max_content: max_w,
    }
}

/// Main MathML Core layout entry point.
pub fn layout(
    node: &NodeInfo,
    child_count: u32,
    constraint: &LayoutConstraint,
) -> LayoutOutput {
    let boxes: Vec<ChildBox> = (0..child_count).map(ChildBox).collect();
    let children_vec: Vec<&ChildBox> = boxes.iter().collect();
    let children = children_vec.as_slice();
    let stretch = constraint
        .custom_constraint
        .as_deref()
        .and_then(StretchTarget::decode);

    match node.tag.as_str() {
        "mo" => layout_mo(node, children, stretch),
        "mspace" => layout_mspace(node),
        "mpadded" => layout_mpadded(node, children, stretch),
        "mfrac" => layout_mfrac(node, children, stretch),
        "msqrt" => layout_radical(node, children, false),
        "mroot" => layout_radical(node, children, true),
        "msub" | "msup" | "msubsup" | "mmultiscripts" => layout_scripts(node, children, stretch),
        "munder" | "mover" | "munderover" => layout_under_over(node, children, stretch),
        "mi" | "mn" | "ms" | "mtext" => layout_token(node, children),
        "mtable" => layout_mtable_wrapper(node, children),
        _ => layout_mrow(node, children, stretch),
    }
}

fn layout_mspace(node: &NodeInfo) -> LayoutOutput {
    let w = attr(node, "width")
        .and_then(|v| host_context::resolve_length_percentage(v, 0))
        .unwrap_or(0)
        .max(0);
    let h = attr(node, "height")
        .and_then(|v| host_context::resolve_length_percentage(v, 0))
        .unwrap_or(0)
        .max(0);
    let d = attr(node, "depth")
        .and_then(|v| host_context::resolve_length_percentage(v, 0))
        .unwrap_or(0)
        .max(0);
    LayoutOutput {
        metrics: BoxMetrics {
            size: Size {
                inline: w,
                block: h + d,
            },
            baseline: h,
            ink_ascent: h,
            ink_descent: d,
            custom_metrics: None,
        },
        placements: Vec::new(),
        paint_ops: Vec::new(),
        replace_children: false,
    }
}

fn layout_token(node: &NodeInfo, children: &[&ChildBox]) -> LayoutOutput {
    // Host wraps token's IFC as child 0 when present.
    let mut base = if let Some(c) = children.first() {
        c.layout(&default_constraint())
    } else {
        BoxMetrics {
            size: Size {
                inline: 0,
                block: 0,
            },
            baseline: 0,
            ink_ascent: 0,
            ink_descent: 0,
            custom_metrics: None,
        }
    };
    if let Some(ch) = single_char_of(node.text.as_deref()) {
        let shaped_ch = if node.style.text_transform_math_auto {
            math_italic_transform(ch).unwrap_or(ch)
        } else {
            ch
        };
        if let Some(gid) = fonts::map_char(node.style.font_id, shaped_ch)
            && let Some(ext) =
                fonts::get_glyph_extents(node.style.font_id, node.style.font_size, gid)
        {
            base.ink_ascent = ext.ascent;
            base.ink_descent = ext.descent;
        }
        let ic = math_table::char_italics_correction(
            node.style.font_id,
            node.style.font_size,
            shaped_ch,
        );
        let accent = math_table::char_top_accent_attachment(
            node.style.font_id,
            node.style.font_size,
            shaped_ch,
        );
        base.custom_metrics = Some(
            MathCustomMetrics {
                italic_correction: ic,
                top_accent_attachment: accent,
            }
            .encode(),
        );
    }
    LayoutOutput {
        metrics: base,
        placements: if children.is_empty() {
            Vec::new()
        } else {
            vec![ChildPlacement {
                child_index: 0,
                offset: Point { x: 0, y: 0 },
            }]
        },
        paint_ops: Vec::new(),
        replace_children: false,
    }
}

fn layout_mtable_wrapper(node: &NodeInfo, children: &[&ChildBox]) -> LayoutOutput {
    let mut m = if let Some(c) = children.first() {
        c.layout(&default_constraint())
    } else {
        BoxMetrics {
            size: Size {
                inline: 0,
                block: 0,
            },
            baseline: 0,
            ink_ascent: 0,
            ink_descent: 0,
            custom_metrics: None,
        }
    };
    let axis = axis_height_for(node);
    let baseline = m.size.block / 2 + axis;
    m.baseline = baseline;
    m.ink_ascent = baseline;
    m.ink_descent = m.size.block - baseline;
    LayoutOutput {
        metrics: m,
        placements: if children.is_empty() {
            Vec::new()
        } else {
            vec![ChildPlacement {
                child_index: 0,
                offset: Point { x: 0, y: 0 },
            }]
        },
        paint_ops: Vec::new(),
        replace_children: false,
    }
}

fn layout_mo(
    node: &NodeInfo,
    children: &[&ChildBox],
    stretch: Option<StretchTarget>,
) -> LayoutOutput {
    let is_display = !node.style.math_style_compact;
    let props = compute_mo_properties(node, None);
    let text = node.text.as_deref().unwrap_or("").trim();
    let dict = lookup_operator(text, OperatorForm::Infix);
    let is_symmetric = attr_bool(node, "symmetric").unwrap_or(dict.symmetric);
    let axis = axis_height_for(node);

    if let Some(ch) = single_char_of(Some(text)) {
        let natural_span = |is_vertical: bool| -> i32 {
            fonts::map_char(node.style.font_id, ch)
                .and_then(|gid| fonts::get_glyph_extents(node.style.font_id, node.style.font_size, gid))
                .map(|ext| {
                    if is_vertical {
                        (ext.ascent + ext.descent).max(0)
                    } else {
                        ext.advance.max(0)
                    }
                })
                .unwrap_or(node.style.font_size)
        };
        let clamp = |mut span: i32, is_vertical: bool| -> i32 {
            let base = natural_span(is_vertical);
            let min_s = attr(node, "minsize")
                .and_then(|v| host_context::resolve_length_percentage(v, base))
                .unwrap_or(0)
                .max(0);
            span = span.max(min_s);
            if let Some(max_s) = attr(node, "maxsize")
                .and_then(|v| host_context::resolve_length_percentage(v, base))
            {
                span = span.min(max_s.max(min_s));
            }
            span
        };

        let request: Option<(bool, i32, Option<(i32, i32)>)> = if props.largeop && is_display {
            let min_h = math_table::math_constants(node.style.font_id, node.style.font_size, true)
                .map(|c| c.display_operator_min_height)
                .filter(|&h| h > 0)
                .unwrap_or(((node.style.font_size as f64) * 1.414) as i32);
            Some((true, min_h, None))
        } else if props.stretchy {
            match (props.stretch_axis, stretch) {
                (StretchAxis::Block, Some(StretchTarget::Block { mut ascent, mut descent })) => {
                    if is_symmetric {
                        let half = (ascent - axis).max(descent + axis);
                        ascent = half + axis;
                        descent = half - axis;
                    }
                    let total = clamp((ascent + descent).max(0), true);
                    (total > 0).then_some((true, total, Some((ascent, descent))))
                },
                (StretchAxis::Inline, Some(StretchTarget::Inline(width))) => {
                    let clamped = clamp(width, false);
                    (clamped > 0).then_some((false, clamped, None))
                },
                _ => None,
            }
        } else {
            None
        };

        if let Some((is_vertical, target_span, block_target)) = request
            && let Some(stretched) = math_table::stretch_glyph(
                node.style.font_id,
                node.style.font_size,
                ch,
                is_vertical,
                target_span,
            )
        {
            let glyph_h = (stretched.ascent + stretched.descent).max(0);
            let (final_ascent, final_descent, baseline_y) = if is_vertical {
                if (props.largeop && is_display) || is_symmetric {
                    let half = glyph_h / 2;
                    let ascent = half + axis;
                    (ascent, glyph_h - ascent, stretched.ascent)
                } else if let Some((req_a, req_d)) = block_target {
                    let ascent = req_a.max(stretched.ascent);
                    let descent = (glyph_h - ascent).max(req_d);
                    let y_shift = ((ascent + descent) - glyph_h) / 2;
                    (ascent, descent, y_shift + stretched.ascent)
                } else {
                    (stretched.ascent, stretched.descent, stretched.ascent)
                }
            } else {
                (stretched.ascent, stretched.descent, stretched.ascent)
            };

            let block = (final_ascent + final_descent).max(0);
            let inline = stretched.inline_size.max(0);
            return LayoutOutput {
                metrics: BoxMetrics {
                    size: Size { inline, block },
                    baseline: final_ascent,
                    ink_ascent: final_ascent,
                    ink_descent: final_descent,
                    custom_metrics: Some(
                        MathCustomMetrics {
                            italic_correction: stretched.italics_correction,
                            top_accent_attachment: stretched.top_accent_attachment,
                        }
                        .encode(),
                    ),
                },
                placements: Vec::new(),
                paint_ops: vec![PaintOp::GlyphRun(GlyphRun {
                    font_id: node.style.font_id,
                    font_size: node.style.font_size,
                    origin: Point {
                        x: 0,
                        y: baseline_y,
                    },
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: inline,
                        height: block,
                    },
                    glyphs: stretched.glyphs,
                })],
                replace_children: true,
            };
        }
    }

    layout_token(node, children)
}

fn layout_mrow(
    node: &NodeInfo,
    children: &[&ChildBox],
    stretch: Option<StretchTarget>,
) -> LayoutOutput {
    let embellished_idx = embellished_operator_index(node, children);
    let forms = infer_row_forms(children);
    let props: Vec<Option<OperatorProps>> = children
        .iter()
        .enumerate()
        .map(|(i, c)| child_operator_props(c, forms[i]))
        .collect();

    let mut metrics_vec: Vec<Option<BoxMetrics>> = vec![None; children.len()];
    let mut deferred = Vec::new();
    let mut target_extents: Option<(i32, i32)> = None;

    for (i, c) in children.iter().enumerate() {
        let info = c.info();
        if !info.style.is_in_flow {
            metrics_vec[i] = Some(c.layout(&default_constraint()));
            continue;
        }
        if embellished_idx == Some(i) {
            let constraint = stretch
                .map(constraint_with_stretch)
                .unwrap_or_else(default_constraint);
            metrics_vec[i] = Some(c.layout(&constraint));
            continue;
        }
        if embellished_idx.is_none()
            && props[i].is_some_and(|p| p.stretchy && p.stretch_axis == StretchAxis::Block)
        {
            deferred.push(i);
            continue;
        }
        let m = c.layout(&default_constraint());
        let ink = (m.ink_ascent, m.ink_descent);
        target_extents = Some(target_extents.map_or(ink, |p| (p.0.max(ink.0), p.1.max(ink.1))));
        metrics_vec[i] = Some(m);
    }

    if target_extents.is_none() {
        for &i in &deferred {
            let m = children[i].layout(&constraint_with_stretch(StretchTarget::Block {
                ascent: 0,
                descent: 0,
            }));
            let ink = (m.ink_ascent, m.ink_descent);
            target_extents =
                Some(target_extents.map_or(ink, |p| (p.0.max(ink.0), p.1.max(ink.1))));
        }
    }
    let (ta, td) = target_extents.unwrap_or((0, 0));
    let stretch_c = constraint_with_stretch(StretchTarget::Block {
        ascent: ta,
        descent: td,
    });
    for i in deferred {
        metrics_vec[i] = Some(children[i].layout(&stretch_c));
    }

    let apply_spacing = embellished_idx.is_none();
    let mut total_inline = 0i32;
    let mut ascent = 0i32;
    let mut descent = 0i32;
    let mut ink_a = 0i32;
    let mut ink_d = 0i32;
    let mut any = false;

    for (i, c) in children.iter().enumerate() {
        if !c.info().style.is_in_flow {
            continue;
        }
        let m = metrics_vec[i].as_ref().unwrap();
        let (ls, rs) = if apply_spacing {
            props[i].map_or((0, 0), |p| (p.lspace, p.rspace))
        } else {
            (0, 0)
        };
        total_inline += ls + m.size.inline + rs;
        let a = m.baseline;
        let d = m.size.block - m.baseline;
        if !any {
            ascent = a;
            descent = d;
            ink_a = m.ink_ascent;
            ink_d = m.ink_descent;
            any = true;
        } else {
            ascent = ascent.max(a);
            descent = descent.max(d);
            ink_a = ink_a.max(m.ink_ascent);
            ink_d = ink_d.max(m.ink_descent);
        }
    }

    let is_rtl = node.style.direction == Direction::Rtl;
    let mut cursor = if is_rtl { total_inline } else { 0 };
    let mut placements = Vec::with_capacity(children.len());
    for (i, c) in children.iter().enumerate() {
        let m = metrics_vec[i].as_ref().unwrap();
        if c.info().style.is_in_flow {
            let (ls, rs) = if apply_spacing {
                props[i].map_or((0, 0), |p| (p.lspace, p.rspace))
            } else {
                (0, 0)
            };
            let x = if is_rtl {
                cursor -= ls + m.size.inline;
                let p = cursor;
                cursor -= rs;
                p
            } else {
                cursor += ls;
                let p = cursor;
                cursor += m.size.inline + rs;
                p
            };
            placements.push(ChildPlacement {
                child_index: i as u32,
                offset: Point {
                    x,
                    y: ascent - m.baseline,
                },
            });
        } else {
            placements.push(ChildPlacement {
                child_index: i as u32,
                offset: Point { x: 0, y: 0 },
            });
        }
    }

    let custom_metrics = embellished_idx.and_then(|i| metrics_vec[i].as_ref()?.custom_metrics.clone());
    LayoutOutput {
        metrics: BoxMetrics {
            size: Size {
                inline: total_inline,
                block: ascent + descent,
            },
            baseline: ascent,
            ink_ascent: ink_a,
            ink_descent: ink_d,
            custom_metrics,
        },
        placements,
        paint_ops: Vec::new(),
        replace_children: false,
    }
}

fn layout_mpadded(
    node: &NodeInfo,
    children: &[&ChildBox],
    stretch: Option<StretchTarget>,
) -> LayoutOutput {
    let mut out = layout_mrow(node, children, stretch);
    let orig_w = out.metrics.size.inline;
    let orig_h = out.metrics.baseline;
    let orig_d = out.metrics.size.block - out.metrics.baseline;

    let new_w = attr(node, "width")
        .and_then(|v| host_context::resolve_length_percentage(v, orig_w))
        .unwrap_or(orig_w)
        .max(0);
    let new_h = attr(node, "height")
        .and_then(|v| host_context::resolve_length_percentage(v, orig_h))
        .unwrap_or(orig_h)
        .max(0);
    let new_d = attr(node, "depth")
        .and_then(|v| host_context::resolve_length_percentage(v, orig_d))
        .unwrap_or(orig_d)
        .max(0);
    let lspace = attr(node, "lspace")
        .and_then(|v| host_context::resolve_length_percentage(v, orig_w))
        .unwrap_or(0)
        .max(0);
    let voffset = attr(node, "voffset")
        .and_then(|v| host_context::resolve_length_percentage(v, orig_h))
        .unwrap_or(0);

    let dx = lspace;
    let dy = (new_h - orig_h) - voffset;
    for p in &mut out.placements {
        p.offset.x += dx;
        p.offset.y += dy;
    }
    out.metrics.size = Size {
        inline: new_w,
        block: new_h + new_d,
    };
    out.metrics.baseline = new_h;
    out.metrics.ink_ascent = new_h;
    out.metrics.ink_descent = new_d;
    out
}

fn layout_mfrac(
    node: &NodeInfo,
    children: &[&ChildBox],
    stretch: Option<StretchTarget>,
) -> LayoutOutput {
    let in_flow: Vec<usize> = children
        .iter()
        .enumerate()
        .filter(|(_, c)| c.info().style.is_in_flow)
        .map(|(i, _)| i)
        .collect();
    if in_flow.len() != 2 {
        return layout_mrow(node, children, stretch);
    }

    let num_i = in_flow[0];
    let den_i = in_flow[1];
    let num_c = if child_operator_props(children[num_i], None).is_some() {
        stretch
            .map(constraint_with_stretch)
            .unwrap_or_else(default_constraint)
    } else {
        default_constraint()
    };
    let num = children[num_i].layout(&num_c);
    let den = children[den_i].layout(&default_constraint());

    let is_display = !node.style.math_style_compact;
    let fs = node.style.font_size;
    let c = math_table::math_constants(node.style.font_id, fs, is_display);
    let axis = c.map(|m| m.axis_height).unwrap_or_else(|| axis_height_for(node));
    let def_thick = c.map(|m| m.rule_thickness).unwrap_or(ONE_PX);
    let thickness = attr(node, "linethickness")
        .and_then(|v| host_context::resolve_length_percentage(v, def_thick))
        .unwrap_or(def_thick)
        .max(0);

    let (num_shift_up, den_shift_down) = if thickness == 0 {
        let top_su = c.map(|m| m.stack_top_shift_up).unwrap_or(fs / 2);
        let bot_sd = c.map(|m| m.stack_bottom_shift_down).unwrap_or(fs / 2);
        let gap_min = c.map(|m| m.stack_gap_min).unwrap_or(def_thick * 3);
        let mut su = top_su;
        let mut sd = bot_sd;
        let gap = (su - num.ink_descent) - (den.ink_ascent - sd);
        if gap < gap_min {
            let diff = (gap_min - gap + 1) / 2;
            su += diff;
            sd += diff;
        }
        (su, sd)
    } else {
        let base_su = c.map(|m| m.num_shift_up).unwrap_or(fs / 2);
        let base_sd = c.map(|m| m.denom_shift_down).unwrap_or(fs / 2);
        let num_gm = c.map(|m| m.num_gap_min).unwrap_or(def_thick);
        let den_gm = c.map(|m| m.denom_gap_min).unwrap_or(def_thick);
        let su = base_su.max(axis + thickness / 2 + num_gm + num.ink_descent);
        let sd = base_sd.max(den.ink_ascent + den_gm + thickness / 2 - axis);
        (su, sd)
    };

    let num_a = num.baseline;
    let num_d = num.size.block - num.baseline;
    let den_a = den.baseline;
    let den_d = den.size.block - den.baseline;

    let mut frac_a = (num_shift_up + num_a).max(den_a - den_shift_down).max(0);
    let mut frac_d = (num_d - num_shift_up).max(den_shift_down + den_d).max(0);
    if thickness > 0 {
        frac_a = frac_a.max(axis + thickness / 2);
        frac_d = frac_d.max(thickness / 2 - axis);
    }

    let content_w = num.size.inline.max(den.size.inline);
    let mut placements = vec![
        ChildPlacement {
            child_index: num_i as u32,
            offset: Point {
                x: (content_w - num.size.inline) / 2,
                y: frac_a - num_shift_up - num_a,
            },
        },
        ChildPlacement {
            child_index: den_i as u32,
            offset: Point {
                x: (content_w - den.size.inline) / 2,
                y: frac_a + den_shift_down - den_a,
            },
        },
    ];
    for (i, c) in children.iter().enumerate() {
        if i != num_i && i != den_i {
            c.layout(&default_constraint());
            placements.push(ChildPlacement {
                child_index: i as u32,
                offset: Point { x: 0, y: 0 },
            });
        }
    }

    let paint_ops = if thickness > 0 {
        vec![PaintOp::ForegroundRect(Rect {
            x: 0,
            y: frac_a - axis - thickness / 2,
            width: content_w,
            height: thickness.max(ONE_PX),
        })]
    } else {
        Vec::new()
    };

    LayoutOutput {
        metrics: BoxMetrics {
            size: Size {
                inline: content_w,
                block: frac_a + frac_d,
            },
            baseline: frac_a,
            ink_ascent: frac_a,
            ink_descent: frac_d,
            custom_metrics: None,
        },
        placements,
        paint_ops,
        replace_children: false,
    }
}

fn layout_radical(node: &NodeInfo, children: &[&ChildBox], is_mroot: bool) -> LayoutOutput {
    let in_flow: Vec<usize> = children
        .iter()
        .enumerate()
        .filter(|(_, c)| c.info().style.is_in_flow)
        .map(|(i, _)| i)
        .collect();
    if is_mroot && in_flow.len() != 2 {
        return layout_mrow(node, children, None);
    }

    let is_display = !node.style.math_style_compact;
    let is_rtl = node.style.direction == Direction::Rtl;
    let fs = node.style.font_size;
    let c = math_table::math_constants(node.style.font_id, fs, is_display);
    let rule_thick = c.map(|m| m.radical_rule_thickness).unwrap_or(ONE_PX).max(ONE_PX);
    let vert_gap = c.map(|m| m.radical_vertical_gap).unwrap_or(rule_thick * 2);
    let extra_asc = c.map(|m| m.radical_extra_ascender).unwrap_or(rule_thick);
    let kern_before = c
        .map(|m| m.radical_kern_before_degree)
        .unwrap_or((fs as f64 * 5.0 / 18.0) as i32);
    let kern_after = c
        .map(|m| m.radical_kern_after_degree)
        .unwrap_or((-fs as f64 * 10.0 / 18.0) as i32);
    let raise_pct = c.map(|m| m.radical_degree_bottom_raise_percent).unwrap_or(60);

    let (base_m, base_placements, idx_m_and_i) = if is_mroot {
        let b = children[in_flow[0]].layout(&default_constraint());
        let idx = children[in_flow[1]].layout(&default_constraint());
        (
            b,
            vec![ChildPlacement {
                child_index: in_flow[0] as u32,
                offset: Point { x: 0, y: 0 },
            }],
            Some((idx, in_flow[1])),
        )
    } else {
        let row = layout_mrow(node, children, None);
        (row.metrics, row.placements, None)
    };

    let base_a = base_m.baseline;
    let base_d = base_m.size.block - base_m.baseline;
    let target_h = base_a + base_d + vert_gap + rule_thick;
    let surd = math_table::stretch_glyph(node.style.font_id, fs, RADICAL_SIGN, true, target_h);

    let (surd_w, surd_a, surd_d) = surd
        .as_ref()
        .map(|s| (s.inline_size, s.ascent, s.descent))
        .unwrap_or((fs / 2, base_a + vert_gap, base_d));
    let surd_h = (surd_a + surd_d).max(0);
    let clearance = if surd_h > target_h {
        vert_gap + (surd_h - target_h) / 2
    } else {
        vert_gap
    };

    let overbar_top = base_a + clearance + rule_thick;
    let mut total_a = overbar_top + extra_asc;
    let mut total_d = base_d.max(surd_h - overbar_top).max(0);

    let (idx_slot_w, idx_shift_up) = if let Some((ref idx, _)) = idx_m_and_i {
        let raise = ((surd_h as i64 * raise_pct as i64) / 100) as i32;
        let idx_d = idx.size.block - idx.baseline;
        let shift_up = raise - total_d + idx_d;
        total_a = total_a.max(shift_up + idx.baseline);
        total_d = total_d.max(idx_d - shift_up);
        ((kern_before + idx.size.inline + kern_after).max(0), shift_up)
    } else {
        (0, 0)
    };

    let (idx_x, surd_x, base_x) = if is_rtl {
        (base_m.size.inline + surd_w + kern_after, base_m.size.inline, 0)
    } else {
        (kern_before, idx_slot_w, idx_slot_w + surd_w)
    };

    let base_y = total_a - base_a;
    let mut placements = Vec::new();
    for mut p in base_placements {
        p.offset.x += base_x;
        p.offset.y += base_y;
        placements.push(p);
    }
    if let Some((idx, idx_i)) = idx_m_and_i {
        placements.push(ChildPlacement {
            child_index: idx_i as u32,
            offset: Point {
                x: idx_x,
                y: total_a - idx_shift_up - idx.baseline,
            },
        });
    }

    let overbar_y = total_a - overbar_top;
    let mut paint_ops = vec![PaintOp::ForegroundRect(Rect {
        x: base_x,
        y: overbar_y,
        width: base_m.size.inline,
        height: rule_thick,
    })];
    if let Some(s) = surd {
        paint_ops.push(PaintOp::GlyphRun(GlyphRun {
            font_id: node.style.font_id,
            font_size: fs,
            origin: Point {
                x: surd_x,
                y: overbar_y + s.ascent,
            },
            bounds: Rect {
                x: surd_x,
                y: overbar_y,
                width: s.inline_size,
                height: surd_h,
            },
            glyphs: s.glyphs,
        }));
    }

    LayoutOutput {
        metrics: BoxMetrics {
            size: Size {
                inline: idx_slot_w + surd_w + base_m.size.inline,
                block: total_a + total_d,
            },
            baseline: total_a,
            ink_ascent: total_a,
            ink_descent: total_d,
            custom_metrics: None,
        },
        placements,
        paint_ops,
        replace_children: false,
    }
}

fn compute_script_shifts(
    node: &NodeInfo,
    base_ink_a: i32,
    base_ink_d: i32,
    sub: Option<&BoxMetrics>,
    sup: Option<&BoxMetrics>,
) -> (i32, i32) {
    let is_display = !node.style.math_style_compact;
    let is_cramped = node.style.math_shift_compact;
    let fs = node.style.font_size;
    let c = math_table::math_constants(node.style.font_id, fs, is_display);
    let xh = fonts::line_metrics(node.style.font_id, fs)
        .map(|l| l.x_height)
        .unwrap_or(fs / 2);

    let sub_sd = c.map(|m| m.subscript_shift_down).unwrap_or(xh / 2);
    let sub_tm = c.map(|m| m.subscript_top_max).unwrap_or((xh * 4) / 5);
    let sub_bdm = c.map(|m| m.subscript_baseline_drop_min).unwrap_or(0);
    let sup_su = c
        .map(|m| {
            if is_cramped {
                m.superscript_shift_up_cramped
            } else {
                m.superscript_shift_up
            }
        })
        .unwrap_or((xh * 4) / 5);
    let sup_bm = c.map(|m| m.superscript_bottom_min).unwrap_or(xh / 4);
    let sup_bdm = c.map(|m| m.superscript_baseline_drop_max).unwrap_or(0);
    let gap_min = c.map(|m| m.sub_superscript_gap_min).unwrap_or(ONE_PX * 4);
    let sup_bm_sub = c
        .map(|m| m.superscript_bottom_max_with_subscript)
        .unwrap_or((xh * 4) / 5);

    let mut sub_shift = sub.map_or(0, |s| {
        sub_sd
            .max(s.ink_ascent - sub_tm)
            .max(base_ink_d + sub_bdm)
    });
    let mut sup_shift = sup.map_or(0, |s| {
        sup_su
            .max(sup_bm + s.ink_descent)
            .max(base_ink_a - sup_bdm)
    });

    if let (Some(sub_m), Some(sup_m)) = (sub, sup) {
        let sub_top = sub_m.ink_ascent - sub_shift;
        let sup_bot = sup_shift - sup_m.ink_descent;
        let gap = sup_bot - sub_top;
        if gap < gap_min {
            let target_sup_bot = (sub_top + gap_min).min(sup_bm_sub);
            if target_sup_bot > sup_bot {
                sup_shift += target_sup_bot - sup_bot;
            }
            let new_gap = (sup_shift - sup_m.ink_descent) - (sub_m.ink_ascent - sub_shift);
            if new_gap < gap_min {
                sub_shift += gap_min - new_gap;
            }
        }
    }
    (sub_shift, sup_shift)
}

fn layout_scripts(
    node: &NodeInfo,
    children: &[&ChildBox],
    stretch: Option<StretchTarget>,
) -> LayoutOutput {
    let in_flow: Vec<usize> = children
        .iter()
        .enumerate()
        .filter(|(_, c)| c.info().style.is_in_flow)
        .map(|(i, _)| i)
        .collect();

    let mut post_pairs: Vec<(Option<usize>, Option<usize>)> = Vec::new();
    let mut pre_pairs: Vec<(Option<usize>, Option<usize>)> = Vec::new();

    match node.tag.as_str() {
        "msub" if in_flow.len() == 2 => post_pairs.push((Some(in_flow[1]), None)),
        "msup" if in_flow.len() == 2 => post_pairs.push((None, Some(in_flow[1]))),
        "msubsup" if in_flow.len() == 3 => post_pairs.push((Some(in_flow[1]), Some(in_flow[2]))),
        "mmultiscripts" if !in_flow.is_empty() => {
            let mut in_pre = false;
            let mut i = 1;
            while i < in_flow.len() {
                if children[in_flow[i]].info().tag == "mprescripts" {
                    if in_pre {
                        return layout_mrow(node, children, stretch);
                    }
                    in_pre = true;
                    i += 1;
                    continue;
                }
                if i + 1 >= in_flow.len() {
                    return layout_mrow(node, children, stretch);
                }
                let sub_i = (children[in_flow[i]].info().tag != "none").then_some(in_flow[i]);
                let sup_i = (children[in_flow[i + 1]].info().tag != "none").then_some(in_flow[i + 1]);
                if in_pre {
                    pre_pairs.push((sub_i, sup_i));
                } else {
                    post_pairs.push((sub_i, sup_i));
                }
                i += 2;
            }
        },
        _ => return layout_mrow(node, children, stretch),
    }

    let base_i = in_flow[0];
    let base_c = if child_operator_props(children[base_i], None).is_some() {
        stretch
            .map(constraint_with_stretch)
            .unwrap_or_else(default_constraint)
    } else {
        default_constraint()
    };
    let base_m = children[base_i].layout(&base_c);
    let base_ic = base_m
        .custom_metrics
        .as_deref()
        .map(MathCustomMetrics::decode)
        .map_or(0, |cm| cm.italic_correction);

    let measure = |pairs: &[(Option<usize>, Option<usize>)]| {
        pairs
            .iter()
            .map(|&(sub_i, sup_i)| {
                (
                    sub_i.map(|i| (i, children[i].layout(&default_constraint()))),
                    sup_i.map(|i| (i, children[i].layout(&default_constraint()))),
                )
            })
            .collect::<Vec<_>>()
    };
    let pre_m = measure(&pre_pairs);
    let post_m = measure(&post_pairs);

    let mut max_sub = 0i32;
    let mut max_sup = 0i32;
    for (sub_o, sup_o) in pre_m.iter().chain(post_m.iter()) {
        let (s, p) = compute_script_shifts(
            node,
            base_m.ink_ascent,
            base_m.ink_descent,
            sub_o.as_ref().map(|(_, m)| m),
            sup_o.as_ref().map(|(_, m)| m),
        );
        max_sub = max_sub.max(s);
        max_sup = max_sup.max(p);
    }

    let mut total_a = base_m.baseline;
    let mut total_d = base_m.size.block - base_m.baseline;
    for (sub_o, sup_o) in pre_m.iter().chain(post_m.iter()) {
        if let Some((_, s)) = sub_o {
            total_a = total_a.max(s.baseline - max_sub);
            total_d = total_d.max(max_sub + (s.size.block - s.baseline));
        }
        if let Some((_, p)) = sup_o {
            total_a = total_a.max(max_sup + p.baseline);
            total_d = total_d.max((p.size.block - p.baseline) - max_sup);
        }
    }

    let space_after = math_table::math_constants(
        node.style.font_id,
        node.style.font_size,
        !node.style.math_style_compact,
    )
    .map(|m| m.space_after_script)
    .unwrap_or(node.style.font_size / 24);

    let mut pre_w = if pre_m.is_empty() { 0 } else { space_after };
    for (s, p) in &pre_m {
        pre_w += s
            .as_ref()
            .map_or(0, |(_, m)| m.size.inline)
            .max(p.as_ref().map_or(0, |(_, m)| m.size.inline));
    }

    let mut placements = Vec::new();
    let mut cursor = if pre_m.is_empty() { 0 } else { space_after };
    for (sub_o, sup_o) in &pre_m {
        let sw = sub_o
            .as_ref()
            .map_or(0, |(_, m)| m.size.inline)
            .max(sup_o.as_ref().map_or(0, |(_, m)| m.size.inline));
        if let Some((i, s)) = sub_o {
            placements.push(ChildPlacement {
                child_index: *i as u32,
                offset: Point {
                    x: cursor + sw - s.size.inline,
                    y: total_a + max_sub - s.baseline,
                },
            });
        }
        if let Some((i, p)) = sup_o {
            placements.push(ChildPlacement {
                child_index: *i as u32,
                offset: Point {
                    x: cursor + sw - p.size.inline,
                    y: total_a - max_sup - p.baseline,
                },
            });
        }
        cursor += sw;
    }

    placements.push(ChildPlacement {
        child_index: base_i as u32,
        offset: Point {
            x: pre_w,
            y: total_a - base_m.baseline,
        },
    });

    let mut post_cursor = pre_w + base_m.size.inline;
    for (idx, (sub_o, sup_o)) in post_m.iter().enumerate() {
        let ic_adj = if idx == 0 { base_ic } else { 0 };
        let sub_w = sub_o
            .as_ref()
            .map_or(0, |(_, m)| (m.size.inline - ic_adj).max(0));
        let sup_w = sup_o.as_ref().map_or(0, |(_, m)| m.size.inline);
        let sw = sub_w.max(sup_w);
        if let Some((i, s)) = sub_o {
            placements.push(ChildPlacement {
                child_index: *i as u32,
                offset: Point {
                    x: post_cursor - ic_adj,
                    y: total_a + max_sub - s.baseline,
                },
            });
        }
        if let Some((i, p)) = sup_o {
            placements.push(ChildPlacement {
                child_index: *i as u32,
                offset: Point {
                    x: post_cursor,
                    y: total_a - max_sup - p.baseline,
                },
            });
        }
        post_cursor += sw;
    }
    let total_w = if post_m.is_empty() {
        post_cursor
    } else {
        post_cursor + space_after
    };

    LayoutOutput {
        metrics: BoxMetrics {
            size: Size {
                inline: total_w,
                block: total_a + total_d,
            },
            baseline: total_a,
            ink_ascent: total_a,
            ink_descent: total_d,
            custom_metrics: None,
        },
        placements,
        paint_ops: Vec::new(),
        replace_children: false,
    }
}

fn layout_under_over(
    node: &NodeInfo,
    children: &[&ChildBox],
    stretch: Option<StretchTarget>,
) -> LayoutOutput {
    let in_flow: Vec<usize> = children
        .iter()
        .enumerate()
        .filter(|(_, c)| c.info().style.is_in_flow)
        .map(|(i, _)| i)
        .collect();

    let (base_i, under_i, over_i) = match node.tag.as_str() {
        "munder" if in_flow.len() == 2 => (in_flow[0], Some(in_flow[1]), None),
        "mover" if in_flow.len() == 2 => (in_flow[0], None, Some(in_flow[1])),
        "munderover" if in_flow.len() == 3 => (in_flow[0], Some(in_flow[1]), Some(in_flow[2])),
        _ => return layout_mrow(node, children, stretch),
    };

    // Movable limits in compact (inline) math-style degrade to scripts!
    if node.style.math_style_compact
        && child_operator_props(children[base_i], None).is_some_and(|p| p.movablelimits)
    {
        let mut fake = node.clone();
        fake.tag = match (under_i, over_i) {
            (Some(_), Some(_)) => "msubsup".to_string(),
            (Some(_), None) => "msub".to_string(),
            _ => "msup".to_string(),
        };
        return layout_scripts(&fake, children, stretch);
    }

    let is_inline_stretchy = |i: usize| {
        child_operator_props(children[i], None)
            .is_some_and(|p| p.stretchy && p.stretch_axis == StretchAxis::Inline)
    };

    // Pass 1: measure non-stretchy children to find target inline width.
    let mut base_m = (!is_inline_stretchy(base_i)).then(|| children[base_i].layout(&default_constraint()));
    let mut under_m = under_i
        .filter(|&i| !is_inline_stretchy(i))
        .map(|i| children[i].layout(&default_constraint()));
    let mut over_m = over_i
        .filter(|&i| !is_inline_stretchy(i))
        .map(|i| children[i].layout(&default_constraint()));

    let mut target_w = base_m
        .as_ref()
        .map_or(0, |m| m.size.inline)
        .max(under_m.as_ref().map_or(0, |m| m.size.inline))
        .max(over_m.as_ref().map_or(0, |m| m.size.inline));

    if target_w == 0 {
        for i in [Some(base_i), under_i, over_i].into_iter().flatten() {
            target_w = target_w.max(children[i].intrinsic_sizes().max_content);
        }
    }

    // Pass 2: stretch inline-axis operators to target_w.
    let stretch_c = constraint_with_stretch(StretchTarget::Inline(target_w));
    if base_m.is_none() {
        base_m = Some(children[base_i].layout(&stretch_c));
    }
    if let Some(ui) = under_i
        && under_m.is_none()
    {
        under_m = Some(children[ui].layout(&stretch_c));
    }
    if let Some(oi) = over_i
        && over_m.is_none()
    {
        over_m = Some(children[oi].layout(&stretch_c));
    }

    let base_m = base_m.unwrap();
    let is_display = !node.style.math_style_compact;
    let fs = node.style.font_size;
    let c = math_table::math_constants(node.style.font_id, fs, is_display);

    let is_accent = attr_bool(node, "accent").unwrap_or_else(|| {
        over_i
            .and_then(|i| child_operator_props(children[i], None))
            .is_some_and(|p| p.accent)
    });
    let is_accentunder = attr_bool(node, "accentunder").unwrap_or_else(|| {
        under_i
            .and_then(|i| child_operator_props(children[i], None))
            .is_some_and(|p| p.accent)
    });

    let base_a = base_m.baseline;
    let base_d = base_m.size.block - base_m.baseline;
    let base_cm = base_m
        .custom_metrics
        .as_deref()
        .map(MathCustomMetrics::decode)
        .unwrap_or_default();

    let overbar_gap = c.map(|m| m.overbar_vertical_gap).unwrap_or(ONE_PX * 2);
    let overbar_extra = c.map(|m| m.overbar_extra_ascender).unwrap_or(ONE_PX);
    let underbar_gap = c.map(|m| m.underbar_vertical_gap).unwrap_or(ONE_PX * 2);
    let underbar_extra = c.map(|m| m.underbar_extra_descender).unwrap_or(ONE_PX);
    let accent_base_h = c.map(|m| m.accent_base_height).unwrap_or(fs / 2);
    let upper_gap = c.map(|m| m.upper_limit_gap_min).unwrap_or(ONE_PX * 3);
    let upper_rise = c.map(|m| m.upper_limit_baseline_rise_min).unwrap_or(fs / 3);
    let lower_gap = c.map(|m| m.lower_limit_gap_min).unwrap_or(ONE_PX * 3);
    let lower_drop = c.map(|m| m.lower_limit_baseline_drop_min).unwrap_or(fs / 3);

    let (over_shift, total_a) = if let Some(ref o) = over_m {
        let shift = if is_accent {
            base_m.ink_ascent.max(accent_base_h) + overbar_gap + o.ink_descent
        } else {
            (base_m.ink_ascent + upper_rise).max(base_m.ink_ascent + upper_gap + o.ink_descent)
        };
        (shift, base_a.max(shift + o.baseline + overbar_extra))
    } else {
        (0, base_a)
    };

    let (under_shift, total_d) = if let Some(ref u) = under_m {
        let shift = if is_accentunder {
            base_m.ink_descent + underbar_gap + u.ink_ascent
        } else {
            (base_m.ink_descent + lower_drop).max(base_m.ink_descent + lower_gap + u.ink_ascent)
        };
        let u_d = u.size.block - u.baseline;
        (shift, base_d.max(shift + u_d + underbar_extra))
    } else {
        (0, base_d)
    };

    let content_w = base_m
        .size
        .inline
        .max(over_m.as_ref().map_or(0, |m| m.size.inline))
        .max(under_m.as_ref().map_or(0, |m| m.size.inline));

    let base_x = (content_w - base_m.size.inline) / 2;
    let mut placements = vec![ChildPlacement {
        child_index: base_i as u32,
        offset: Point {
            x: base_x,
            y: total_a - base_a,
        },
    }];

    if let (Some(oi), Some(o)) = (over_i, over_m) {
        let o_cm = o
            .custom_metrics
            .as_deref()
            .map(MathCustomMetrics::decode)
            .unwrap_or_default();
        let ox = if is_accent
            && let (Some(ba), Some(oa)) = (base_cm.top_accent_attachment, o_cm.top_accent_attachment)
        {
            base_x + ba - oa
        } else {
            let ic = if is_accent { 0 } else { base_cm.italic_correction / 2 };
            (content_w - o.size.inline) / 2 + ic
        };
        placements.push(ChildPlacement {
            child_index: oi as u32,
            offset: Point {
                x: ox,
                y: total_a - over_shift - o.baseline,
            },
        });
    }

    if let (Some(ui), Some(u)) = (under_i, under_m) {
        let ic = if is_accentunder {
            0
        } else {
            base_cm.italic_correction / 2
        };
        placements.push(ChildPlacement {
            child_index: ui as u32,
            offset: Point {
                x: (content_w - u.size.inline) / 2 - ic,
                y: total_a + under_shift - u.baseline,
            },
        });
    }

    LayoutOutput {
        metrics: BoxMetrics {
            size: Size {
                inline: content_w,
                block: total_a + total_d,
            },
            baseline: total_a,
            ink_ascent: total_a,
            ink_descent: total_d,
            custom_metrics: None,
        },
        placements,
        paint_ops: Vec::new(),
        replace_children: false,
    }
}
