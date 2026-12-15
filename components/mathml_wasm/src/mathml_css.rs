/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Default MathML Core UA stylesheet returned by `mathml-core.wasm`'s `register()`.

pub const MATHML_UA_CSS: &str = r#"
@namespace url(http://www.w3.org/1998/Math/MathML);

* {
  display: block;
  font-size: math;
  writing-mode: horizontal-tb !important;
}

math {
  direction: ltr;
  text-indent: 0;
  letter-spacing: normal;
  line-height: normal;
  word-spacing: normal;
  font-family: math, serif;
  font-size: inherit;
  font-style: normal;
  font-weight: normal;
  display: inline-block;
  math-style: compact;
  math-depth: 0;
  text-rendering: optimizeLegibility;
}

math[display="block" i] {
  display: block;
  math-style: normal;
}

math[display="inline" i] {
  display: inline-block;
  math-style: compact;
}

mphantom { visibility: hidden; }
mi { text-transform: math-auto; }
mfrac { padding-inline: 1px; }
mfrac > * { math-depth: auto-add; math-style: compact; }
mfrac > :nth-child(2) { math-shift: compact; }

mroot > :not(:first-child) { math-depth: add(2); math-style: compact; }
mroot, msqrt { math-shift: compact; }

msub > :not(:first-child),
msup > :not(:first-child),
msubsup > :not(:first-child),
mmultiscripts > :not(:first-child) {
  math-depth: add(1);
  math-style: compact;
}

msub > :nth-child(2),
msubsup > :nth-child(2),
mmultiscripts > :nth-child(even),
mmultiscripts > mprescripts ~ :nth-child(odd),
mover[accent="true" i] > :first-child,
munderover[accent="true" i] > :first-child {
  math-shift: compact;
}

mmultiscripts > mprescripts ~ :nth-child(even) {
  math-shift: inherit;
}

munder > :nth-child(2),
munderover > :nth-child(2),
mover > :nth-child(2),
munderover > :nth-child(3) {
  math-depth: add(1);
  math-style: compact;
}

munder[accentunder="true" i] > :nth-child(2),
munderover[accentunder="true" i] > :nth-child(2),
mover[accent="true" i] > :nth-child(2),
munderover[accent="true" i] > :nth-child(3) {
  math-depth: add(0);
}

mtable {
  display: inline-table;
  math-style: compact;
  border-collapse: separate;
  border-spacing: 0;
  text-indent: 0;
}
mtr { display: table-row; vertical-align: baseline; }
mtd {
  display: table-cell;
  text-align: center;
  vertical-align: inherit;
  white-space: nowrap;
  padding: 0.5ex 0.4em;
}

merror { border: 1px solid red; background-color: lightyellow; }
merror * { color: inherit; }
maction > :not(:first-child),
semantics > :not(:first-child) { display: none; }
:any-link { text-decoration: none !important; }
"#;
