/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Compact binary encoding for MathML-specific payloads carried through the
//! generic `servo:layout@0.2.0` opaque extension slots (`custom-constraint`,
//! `custom-metrics`, and `query-custom`).

use crate::operator_dictionary::OperatorForm;

/// Axis along which an operator stretches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StretchAxis {
    Inline = 0,
    Block = 1,
}

/// Domain-specific stretch constraint forwarded from a parent (`mrow`, `mover`,
/// `munder`, `munderover`) to a stretchy embellished operator child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StretchTarget {
    Block { ascent: i32, descent: i32 },
    Inline(i32),
}

impl StretchTarget {
    pub fn encode(self) -> Vec<u8> {
        match self {
            Self::Block { ascent, descent } => {
                let mut buf = Vec::with_capacity(9);
                buf.push(1);
                buf.extend_from_slice(&ascent.to_le_bytes());
                buf.extend_from_slice(&descent.to_le_bytes());
                buf
            },
            Self::Inline(width) => {
                let mut buf = Vec::with_capacity(5);
                buf.push(2);
                buf.extend_from_slice(&width.to_le_bytes());
                buf
            },
        }
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        match *bytes.first()? {
            1 if bytes.len() >= 9 => Some(Self::Block {
                ascent: i32::from_le_bytes(bytes[1..5].try_into().ok()?),
                descent: i32::from_le_bytes(bytes[5..9].try_into().ok()?),
            }),
            2 if bytes.len() >= 5 => Some(Self::Inline(i32::from_le_bytes(
                bytes[1..5].try_into().ok()?,
            ))),
            _ => None,
        }
    }
}

/// Domain-specific metrics returned inside `box-metrics.custom-metrics`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MathCustomMetrics {
    pub italic_correction: i32,
    pub top_accent_attachment: Option<i32>,
}

impl MathCustomMetrics {
    pub fn encode(self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(9);
        buf.extend_from_slice(&self.italic_correction.to_le_bytes());
        match self.top_accent_attachment {
            Some(v) => {
                buf.push(1);
                buf.extend_from_slice(&v.to_le_bytes());
            },
            None => buf.push(0),
        }
        buf
    }

    pub fn decode(bytes: &[u8]) -> Self {
        if bytes.len() < 5 {
            return Self::default();
        }
        let italic_correction = i32::from_le_bytes(bytes[0..4].try_into().unwrap_or([0; 4]));
        let top_accent_attachment = if bytes[4] == 1 && bytes.len() >= 9 {
            Some(i32::from_le_bytes(bytes[5..9].try_into().unwrap_or([0; 4])))
        } else {
            None
        };
        Self {
            italic_correction,
            top_accent_attachment,
        }
    }
}

/// Embellished-operator properties queried pre-layout via `query-custom`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperatorProps {
    pub stretch_axis: StretchAxis,
    pub stretchy: bool,
    pub largeop: bool,
    pub movablelimits: bool,
    pub accent: bool,
    pub lspace: i32,
    pub rspace: i32,
}

impl OperatorProps {
    pub fn encode(self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(10);
        let flags: u8 = (self.stretch_axis as u8)
            | ((self.stretchy as u8) << 1)
            | ((self.largeop as u8) << 2)
            | ((self.movablelimits as u8) << 3)
            | ((self.accent as u8) << 4);
        buf.push(flags);
        buf.extend_from_slice(&self.lspace.to_le_bytes());
        buf.extend_from_slice(&self.rspace.to_le_bytes());
        buf
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 9 {
            return None;
        }
        let flags = bytes[0];
        let stretch_axis = if (flags & 1) == 0 {
            StretchAxis::Inline
        } else {
            StretchAxis::Block
        };
        Some(Self {
            stretch_axis,
            stretchy: (flags & (1 << 1)) != 0,
            largeop: (flags & (1 << 2)) != 0,
            movablelimits: (flags & (1 << 3)) != 0,
            accent: (flags & (1 << 4)) != 0,
            lspace: i32::from_le_bytes(bytes[1..5].try_into().ok()?),
            rspace: i32::from_le_bytes(bytes[5..9].try_into().ok()?),
        })
    }
}

/// Pre-layout tree queries sent via `child-box.query-custom(query)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MathQuery {
    /// Returns `[1]` if the subtree is MathML Core space-like, `[0]` otherwise.
    IsSpaceLike,
    /// Returns encoded `OperatorProps` if the subtree is an embellished operator.
    OperatorProps(Option<OperatorForm>),
}

impl MathQuery {
    pub fn encode(self) -> Vec<u8> {
        match self {
            Self::IsSpaceLike => vec![1],
            Self::OperatorProps(form) => {
                let f = match form {
                    None => 0,
                    Some(OperatorForm::Prefix) => 1,
                    Some(OperatorForm::Infix) => 2,
                    Some(OperatorForm::Postfix) => 3,
                };
                vec![2, f]
            },
        }
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        match *bytes.first()? {
            1 => Some(Self::IsSpaceLike),
            2 => {
                let form = match bytes.get(1).copied().unwrap_or(0) {
                    1 => Some(OperatorForm::Prefix),
                    2 => Some(OperatorForm::Infix),
                    3 => Some(OperatorForm::Postfix),
                    _ => None,
                };
                Some(Self::OperatorProps(form))
            },
            _ => None,
        }
    }
}
