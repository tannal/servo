/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! `mathml-core.wasm` — First-class WebAssembly Component implementing the full
//! W3C MathML Core layout engine against Servo's `servo:layout@0.2.0` WIT ABI.

wit_bindgen::generate!({
    path: "../layout/wit/servo_layout.wit",
    world: "layout-plugin",
});

mod layout_engine;
mod math_table;
mod mathml_css;
mod operator_dictionary;
mod protocol;

use exports::servo::layout::plugin::{Guest, PluginManifest};
use servo::layout::types::{IntrinsicSizes, LayoutConstraint, LayoutOutput, NodeInfo};

struct MathMLCorePlugin;

impl Guest for MathMLCorePlugin {
    fn register() -> PluginManifest {
        PluginManifest {
            name: "mathml-core".to_string(),
            namespaces: vec!["http://www.w3.org/1998/Math/MathML".to_string()],
            display_names: vec!["math".to_string()],
            ua_stylesheet: Some(mathml_css::MATHML_UA_CSS.to_string()),
            layout_attributes: vec![
                "linethickness".to_string(),
                "lspace".to_string(),
                "rspace".to_string(),
                "minsize".to_string(),
                "maxsize".to_string(),
                "stretchy".to_string(),
                "symmetric".to_string(),
                "largeop".to_string(),
                "movablelimits".to_string(),
                "accent".to_string(),
                "accentunder".to_string(),
                "form".to_string(),
                "width".to_string(),
                "height".to_string(),
                "depth".to_string(),
                "voffset".to_string(),
            ],
            leaf_tags: vec![
                "mo".to_string(),
                "mi".to_string(),
                "mn".to_string(),
                "ms".to_string(),
                "mtext".to_string(),
            ],
        }
    }

    fn query_custom(node: NodeInfo, child_count: u32, query: Vec<u8>) -> Option<Vec<u8>> {
        layout_engine::query_custom(&node, child_count, &query)
    }

    fn compute_intrinsic_sizes(node: NodeInfo, child_count: u32) -> IntrinsicSizes {
        layout_engine::intrinsic_sizes(&node, child_count)
    }

    fn layout(
        node: NodeInfo,
        child_count: u32,
        constraint: LayoutConstraint,
    ) -> LayoutOutput {
        layout_engine::layout(&node, child_count, &constraint)
    }
}

export!(MathMLCorePlugin);
