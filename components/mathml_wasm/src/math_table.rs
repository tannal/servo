/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust OpenType `MATH` table reader running inside `mathml-core.wasm`.
//!
//! Reads the raw `"MATH"` OpenType table once per `font-id` via the generic
//! `servo:layout/fonts.read-table` host import and caches it in Wasm memory.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::servo::layout::fonts;
use crate::servo::layout::types::GlyphInstance;

const MATH_TAG: u32 = u32::from_be_bytes(*b"MATH");
const EXTENDER_FLAG: u16 = 0x0001;

thread_local! {
    /// Per-font-id cache of raw OpenType `MATH` table bytes (`None` if font has no MATH table).
    static MATH_TABLE_CACHE: RefCell<HashMap<u64, Option<Vec<u8>>>> = RefCell::new(HashMap::new());
}

fn with_math_table<R>(font_id: u64, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
    MATH_TABLE_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        let entry = map
            .entry(font_id)
            .or_insert_with(|| fonts::read_table(font_id, MATH_TAG));
        f(entry.as_deref())
    })
}

#[inline]
fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

#[inline]
fn read_i16(data: &[u8], offset: usize) -> Option<i16> {
    let bytes: [u8; 2] = data.get(offset..offset + 2)?.try_into().ok()?;
    Some(i16::from_be_bytes(bytes))
}

#[inline]
fn read_math_value_record(data: &[u8], offset: usize) -> Option<i16> {
    read_i16(data, offset)
}

fn coverage_index(table: &[u8], glyph_id: u16) -> Option<usize> {
    let format = read_u16(table, 0)?;
    match format {
        1 => {
            let count = read_u16(table, 2)? as usize;
            let (mut lo, mut hi) = (0usize, count);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let g = read_u16(table, 4 + mid * 2)?;
                if g < glyph_id {
                    lo = mid + 1;
                } else if g > glyph_id {
                    hi = mid;
                } else {
                    return Some(mid);
                }
            }
            None
        },
        2 => {
            let range_count = read_u16(table, 2)? as usize;
            let (mut lo, mut hi) = (0usize, range_count);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let base = 4 + mid * 6;
                let start = read_u16(table, base)?;
                let end = read_u16(table, base + 2)?;
                if glyph_id < start {
                    hi = mid;
                } else if glyph_id > end {
                    lo = mid + 1;
                } else {
                    let start_cov = read_u16(table, base + 4)? as usize;
                    return Some(start_cov + (glyph_id - start) as usize);
                }
            }
            None
        },
        _ => None,
    }
}

struct MathTableView<'a> {
    data: &'a [u8],
    constants_offset: usize,
    glyph_info_offset: usize,
    variants_offset: usize,
}

impl<'a> MathTableView<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        if read_u16(data, 0)? != 1 {
            return None;
        }
        Some(Self {
            data,
            constants_offset: read_u16(data, 4)? as usize,
            glyph_info_offset: read_u16(data, 6)? as usize,
            variants_offset: read_u16(data, 8)? as usize,
        })
    }

    fn constants_slice(&self) -> Option<&'a [u8]> {
        (self.constants_offset != 0)
            .then(|| self.data.get(self.constants_offset..))
            .flatten()
    }

    fn glyph_info_slice(&self) -> Option<&'a [u8]> {
        (self.glyph_info_offset != 0)
            .then(|| self.data.get(self.glyph_info_offset..))
            .flatten()
    }

    fn variants_slice(&self) -> Option<&'a [u8]> {
        (self.variants_offset != 0)
            .then(|| self.data.get(self.variants_offset..))
            .flatten()
    }

    fn glyph_italics_correction(&self, glyph_id: u16) -> Option<i16> {
        let gi = self.glyph_info_slice()?;
        let ic_offset = read_u16(gi, 0)? as usize;
        if ic_offset == 0 {
            return None;
        }
        let ic_table = gi.get(ic_offset..)?;
        let cov_offset = read_u16(ic_table, 0)? as usize;
        let count = read_u16(ic_table, 2)? as usize;
        let idx = coverage_index(ic_table.get(cov_offset..)?, glyph_id)?;
        (idx < count)
            .then(|| read_math_value_record(ic_table, 4 + idx * 4))
            .flatten()
    }

    fn glyph_top_accent_attachment(&self, glyph_id: u16) -> Option<i16> {
        let gi = self.glyph_info_slice()?;
        let accent_offset = read_u16(gi, 2)? as usize;
        if accent_offset == 0 {
            return None;
        }
        let accent_table = gi.get(accent_offset..)?;
        let cov_offset = read_u16(accent_table, 0)? as usize;
        let count = read_u16(accent_table, 2)? as usize;
        let idx = coverage_index(accent_table.get(cov_offset..)?, glyph_id)?;
        (idx < count)
            .then(|| read_math_value_record(accent_table, 4 + idx * 4))
            .flatten()
    }

    fn glyph_construction(&self, glyph_id: u16, is_vertical: bool) -> Option<(u16, &'a [u8])> {
        let variants = self.variants_slice()?;
        let min_overlap = read_u16(variants, 0)?;
        let vert_cov_offset = read_u16(variants, 2)? as usize;
        let horiz_cov_offset = read_u16(variants, 4)? as usize;
        let vert_count = read_u16(variants, 6)? as usize;
        let horiz_count = read_u16(variants, 8)? as usize;

        let (cov_offset, count, array_start) = if is_vertical {
            (vert_cov_offset, vert_count, 10)
        } else {
            (horiz_cov_offset, horiz_count, 10 + vert_count * 2)
        };
        if cov_offset == 0 || count == 0 {
            return None;
        }
        let idx = coverage_index(variants.get(cov_offset..)?, glyph_id)?;
        if idx >= count {
            return None;
        }
        let construction_offset = read_u16(variants, array_start + idx * 2)? as usize;
        if construction_offset == 0 {
            return None;
        }
        Some((min_overlap, variants.get(construction_offset..)?))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MathConstants {
    pub axis_height: i32,
    pub display_operator_min_height: i32,
    pub accent_base_height: i32,
    pub rule_thickness: i32,
    pub num_shift_up: i32,
    pub num_gap_min: i32,
    pub denom_shift_down: i32,
    pub denom_gap_min: i32,
    pub stack_top_shift_up: i32,
    pub stack_bottom_shift_down: i32,
    pub stack_gap_min: i32,
    pub radical_vertical_gap: i32,
    pub radical_rule_thickness: i32,
    pub radical_extra_ascender: i32,
    pub radical_kern_before_degree: i32,
    pub radical_kern_after_degree: i32,
    pub radical_degree_bottom_raise_percent: i32,
    pub subscript_shift_down: i32,
    pub subscript_top_max: i32,
    pub subscript_baseline_drop_min: i32,
    pub superscript_shift_up: i32,
    pub superscript_shift_up_cramped: i32,
    pub superscript_bottom_min: i32,
    pub superscript_baseline_drop_max: i32,
    pub sub_superscript_gap_min: i32,
    pub superscript_bottom_max_with_subscript: i32,
    pub space_after_script: i32,
    pub upper_limit_gap_min: i32,
    pub upper_limit_baseline_rise_min: i32,
    pub lower_limit_gap_min: i32,
    pub lower_limit_baseline_drop_min: i32,
    pub overbar_vertical_gap: i32,
    pub overbar_extra_ascender: i32,
    pub underbar_vertical_gap: i32,
    pub underbar_extra_descender: i32,
}

#[inline]
fn scale_fu(value: i32, font_size: i32, upem: u16) -> i32 {
    if upem == 0 {
        return 0;
    }
    ((value as i64 * font_size as i64) / upem as i64) as i32
}

pub fn math_constants(font_id: u64, font_size: i32, is_display: bool) -> Option<MathConstants> {
    let lm = fonts::line_metrics(font_id, font_size)?;
    let upem = lm.units_per_em;
    if upem == 0 {
        return None;
    }
    with_math_table(font_id, |table| {
        let view = MathTableView::parse(table?)?;
        let c = view.constants_slice()?;
        if c.len() < 214 {
            return None;
        }
        let u16_au = |off: usize| scale_fu(read_u16(c, off).unwrap_or(0) as i32, font_size, upem);
        let rec_au = |idx: usize| {
            scale_fu(
                read_math_value_record(c, 8 + idx * 4).unwrap_or(0) as i32,
                font_size,
                upem,
            )
        };
        let (num_su, denom_sd, num_gm, denom_gm, st_su, st_sd, st_gm, rad_vg) = if is_display {
            (
                rec_au(29),
                rec_au(31),
                rec_au(33),
                rec_au(36),
                rec_au(19),
                rec_au(21),
                rec_au(23),
                rec_au(46),
            )
        } else {
            (
                rec_au(28),
                rec_au(30),
                rec_au(32),
                rec_au(35),
                rec_au(18),
                rec_au(20),
                rec_au(22),
                rec_au(45),
            )
        };
        Some(MathConstants {
            axis_height: rec_au(1),
            display_operator_min_height: u16_au(6),
            accent_base_height: rec_au(2),
            rule_thickness: rec_au(34),
            num_shift_up: num_su,
            num_gap_min: num_gm,
            denom_shift_down: denom_sd,
            denom_gap_min: denom_gm,
            stack_top_shift_up: st_su,
            stack_bottom_shift_down: st_sd,
            stack_gap_min: st_gm,
            radical_vertical_gap: rad_vg,
            radical_rule_thickness: rec_au(47),
            radical_extra_ascender: rec_au(48),
            radical_kern_before_degree: rec_au(49),
            radical_kern_after_degree: rec_au(50),
            radical_degree_bottom_raise_percent: read_i16(c, 212).unwrap_or(60) as i32,
            subscript_shift_down: rec_au(4),
            subscript_top_max: rec_au(5),
            subscript_baseline_drop_min: rec_au(6),
            superscript_shift_up: rec_au(7),
            superscript_shift_up_cramped: rec_au(8),
            superscript_bottom_min: rec_au(9),
            superscript_baseline_drop_max: rec_au(10),
            sub_superscript_gap_min: rec_au(11),
            superscript_bottom_max_with_subscript: rec_au(12),
            space_after_script: rec_au(13),
            upper_limit_gap_min: rec_au(14),
            upper_limit_baseline_rise_min: rec_au(15),
            lower_limit_gap_min: rec_au(16),
            lower_limit_baseline_drop_min: rec_au(17),
            overbar_vertical_gap: rec_au(39),
            overbar_extra_ascender: rec_au(41),
            underbar_vertical_gap: rec_au(42),
            underbar_extra_descender: rec_au(44),
        })
    })
}

pub fn char_italics_correction(font_id: u64, font_size: i32, ch: char) -> i32 {
    let Some(lm) = fonts::line_metrics(font_id, font_size) else {
        return 0;
    };
    let Some(gid) = fonts::map_char(font_id, ch) else {
        return 0;
    };
    let Ok(gid_u16) = u16::try_from(gid) else {
        return 0;
    };
    with_math_table(font_id, |table| {
        let view = table.and_then(MathTableView::parse)?;
        let val = view.glyph_italics_correction(gid_u16)?;
        Some(scale_fu(val as i32, font_size, lm.units_per_em))
    })
    .unwrap_or(0)
}

pub fn char_top_accent_attachment(font_id: u64, font_size: i32, ch: char) -> Option<i32> {
    let lm = fonts::line_metrics(font_id, font_size)?;
    let gid = fonts::map_char(font_id, ch)?;
    let gid_u16 = u16::try_from(gid).ok()?;
    with_math_table(font_id, |table| {
        let view = MathTableView::parse(table?)?;
        let val = view.glyph_top_accent_attachment(gid_u16)?;
        Some(scale_fu(val as i32, font_size, lm.units_per_em))
    })
}

pub struct StretchedGlyph {
    pub glyphs: Vec<GlyphInstance>,
    pub inline_size: i32,
    pub ascent: i32,
    pub descent: i32,
    pub italics_correction: i32,
    pub top_accent_attachment: Option<i32>,
}

#[derive(Clone, Copy)]
struct RawPart {
    glyph_id: u32,
    start_conn: u16,
    end_conn: u16,
    full_advance: u16,
    flags: u16,
}

pub fn stretch_glyph(
    font_id: u64,
    font_size: i32,
    ch: char,
    is_vertical: bool,
    target_size: i32,
) -> Option<StretchedGlyph> {
    let lm = fonts::line_metrics(font_id, font_size)?;
    let upem = lm.units_per_em;
    if upem == 0 {
        return None;
    }
    let base_gid = fonts::map_char(font_id, ch)?;

    with_math_table(font_id, |table| {
        let view = table.and_then(MathTableView::parse);
        let make_single = |glyph_id: u32| -> StretchedGlyph {
            let ext = fonts::get_glyph_extents(font_id, font_size, glyph_id).unwrap_or(
                fonts::GlyphExtents {
                    advance: 0,
                    ascent: 0,
                    descent: 0,
                    x_bearing: 0,
                    width: 0,
                },
            );
            let (ic, accent) = if let (Some(v), Ok(g16)) = (&view, u16::try_from(glyph_id)) {
                let ic = v
                    .glyph_italics_correction(g16)
                    .map(|val| scale_fu(val as i32, font_size, upem))
                    .unwrap_or(0);
                let accent = v
                    .glyph_top_accent_attachment(g16)
                    .map(|val| scale_fu(val as i32, font_size, upem));
                (ic, accent)
            } else {
                (0, None)
            };
            StretchedGlyph {
                glyphs: vec![GlyphInstance {
                    glyph_id,
                    x: 0,
                    y: 0,
                }],
                inline_size: ext.advance.max(0),
                ascent: ext.ascent,
                descent: ext.descent,
                italics_correction: ic,
                top_accent_attachment: accent,
            }
        };

        let Some(view) = view.as_ref() else {
            return Some(make_single(base_gid));
        };
        let Ok(base_g16) = u16::try_from(base_gid) else {
            return Some(make_single(base_gid));
        };
        let Some((min_overlap_fu, construction)) = view.glyph_construction(base_g16, is_vertical)
        else {
            return Some(make_single(base_gid));
        };

        let assembly_offset = read_u16(construction, 0).unwrap_or(0) as usize;
        let variant_count = read_u16(construction, 2).unwrap_or(0) as usize;
        let mut last_variant: Option<u32> = None;
        for i in 0..variant_count {
            let off = 4 + i * 4;
            let (Some(vgid), Some(adv_fu)) = (read_u16(construction, off), read_u16(construction, off + 2)) else {
                break;
            };
            last_variant = Some(vgid as u32);
            if scale_fu(adv_fu as i32, font_size, upem) >= target_size {
                return Some(make_single(vgid as u32));
            }
        }

        if assembly_offset != 0
            && let Some(assembly) = construction.get(assembly_offset..)
            && let (Some(ic_fu), Some(part_count)) =
                (read_math_value_record(assembly, 0), read_u16(assembly, 4))
        {
            let mut parts = Vec::with_capacity(part_count as usize);
            for i in 0..part_count as usize {
                let off = 6 + i * 10;
                let (Some(gid), Some(sc), Some(ec), Some(fa), Some(fl)) = (
                    read_u16(assembly, off),
                    read_u16(assembly, off + 2),
                    read_u16(assembly, off + 4),
                    read_u16(assembly, off + 6),
                    read_u16(assembly, off + 8),
                ) else {
                    break;
                };
                parts.push(RawPart {
                    glyph_id: gid as u32,
                    start_conn: sc,
                    end_conn: ec,
                    full_advance: fa,
                    flags: fl,
                });
            }
            if !parts.is_empty() {
                let min_ov = scale_fu(min_overlap_fu as i32, font_size, upem).max(0);
                let ic = scale_fu(ic_fu as i32, font_size, upem);
                if let Some(assembled) = assemble_parts(
                    font_id,
                    font_size,
                    upem,
                    &parts,
                    is_vertical,
                    target_size,
                    min_ov,
                    ic,
                ) {
                    return Some(assembled);
                }
            }
        }

        Some(make_single(last_variant.unwrap_or(base_gid)))
    })
}

#[expect(clippy::too_many_arguments)]
fn assemble_parts(
    font_id: u64,
    font_size: i32,
    upem: u16,
    parts: &[RawPart],
    is_vertical: bool,
    target_size: i32,
    min_overlap: i32,
    italics_correction: i32,
) -> Option<StretchedGlyph> {
    let is_ext = |p: &RawPart| (p.flags & EXTENDER_FLAG) != 0;
    let to_au = |v: u16| scale_fu(v as i32, font_size, upem);

    let non_ext = parts.iter().filter(|p| !is_ext(p)).count();
    let ext_cnt = parts.len() - non_ext;

    let build_seq = |k: usize| -> Vec<&RawPart> {
        let mut seq = Vec::with_capacity(non_ext + ext_cnt * k);
        for p in parts {
            if is_ext(p) {
                for _ in 0..k {
                    seq.push(p);
                }
            } else {
                seq.push(p);
            }
        }
        seq
    };

    let max_span = |seq: &[&RawPart]| -> i32 {
        if seq.is_empty() {
            return 0;
        }
        let mut span = to_au(seq[0].full_advance);
        for pair in seq.windows(2) {
            let max_c = to_au(pair[0].end_conn).min(to_au(pair[1].start_conn));
            let ov = min_overlap.min(max_c).max(0);
            span += to_au(pair[1].full_advance) - ov;
        }
        span
    };

    let mut k = if non_ext == 0 { 1 } else { 0 };
    let mut seq = build_seq(k);
    if ext_cnt > 0 {
        while max_span(&seq) < target_size && k < 256 {
            k += 1;
            seq = build_seq(k);
        }
    }
    if seq.is_empty() {
        return None;
    }

    let mut overlaps = Vec::with_capacity(seq.len().saturating_sub(1));
    let mut max_extra = 0i32;
    for pair in seq.windows(2) {
        let max_c = to_au(pair[0].end_conn).min(to_au(pair[1].start_conn)).max(0);
        let base_ov = min_overlap.min(max_c);
        overlaps.push((base_ov, max_c));
        max_extra += max_c - base_ov;
    }
    let excess = (max_span(&seq) - target_size).max(0);
    let extra_ratio = if max_extra > 0 && excess > 0 {
        (excess as f64 / max_extra as f64).min(1.0)
    } else {
        0.0
    };

    let mut glyphs = Vec::with_capacity(seq.len());
    let mut cursor = 0i32;
    let mut max_ascent = i32::MIN;
    let mut max_descent = i32::MIN;
    let mut max_inline = 0i32;

    for (i, part) in seq.iter().enumerate() {
        if i > 0 {
            let (base_ov, max_c) = overlaps[i - 1];
            let extra = ((max_c - base_ov) as f64 * extra_ratio) as i32;
            cursor -= base_ov + extra;
        }
        let ext = fonts::get_glyph_extents(font_id, font_size, part.glyph_id).unwrap_or(
            fonts::GlyphExtents {
                advance: 0,
                ascent: 0,
                descent: 0,
                x_bearing: 0,
                width: 0,
            },
        );
        if is_vertical {
            max_inline = max_inline.max(ext.advance);
            max_ascent = max_ascent.max(cursor + ext.ascent);
            max_descent = max_descent.max(ext.descent - cursor);
            glyphs.push(GlyphInstance {
                glyph_id: part.glyph_id,
                x: 0,
                y: -cursor,
            });
        } else {
            max_ascent = max_ascent.max(ext.ascent);
            max_descent = max_descent.max(ext.descent);
            glyphs.push(GlyphInstance {
                glyph_id: part.glyph_id,
                x: cursor,
                y: 0,
            });
        }
        cursor += to_au(part.full_advance);
    }

    Some(StretchedGlyph {
        glyphs,
        inline_size: if is_vertical {
            max_inline.max(0)
        } else {
            cursor.max(0)
        },
        ascent: if max_ascent == i32::MIN { 0 } else { max_ascent },
        descent: if max_descent == i32::MIN { 0 } else { max_descent },
        italics_correction,
        top_accent_attachment: None,
    })
}
