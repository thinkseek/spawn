Third-party notices: Spawn web dashboard
=========================================

persona (https://github.com/nwverse/persona)
-------------------------------------------
Spawn's theme layer (src/styles/spawn.css) follows persona's token roles
(page, canvas, surface, inset, hover, line, line-strong, ink, ink-2, ink-3,
pale status tints), its shadow ladder (hairline, card, raised, overlay: a
1 px ring in the line colour plus soft shadows), its status roles for agents
(needs you, working, waiting, ok, failed, idle), and its fixed sidebar row
heights (32 px, 44 px on touch). persona takes those tokens from Beautiful
UI (below). `selected` and the colour values are Spawn's own (oklch, low
saturation). Used under the MIT License:

MIT License

Copyright (c) 2026 nwverse

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

Beautiful UI (https://www.beautifului.dev/)
-------------------------------------------
persona's web tokens (its styles.css: "Design tokens, keyframes and component
grammar from Beautiful UI") are Beautiful UI's, so the roles above come from
there through persona. Used under the MIT License:

MIT License

Copyright (c) 2026 Shane Levine

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

Multica
-------
src/styles/tokens.css and src/styles/base.css: see NOTICE and
LICENSE-MULTICA in this directory.

affectUI (https://www.affectui.com)
-----------------------------------
src/components/ui/*.tsx (6 files — badge.tsx, button.tsx, card.tsx,
kpi-chart.tsx, segmented-control.tsx, skeleton.tsx; all six hashes in
src/components/ui/affectui.sha256 verify OK): affectUI's free components, each taken
unchanged from its registry item at https://www.affectui.com/r/<name>.json
on 2026-11-13 (the item's one file, byte for byte). The sha256 of each file
as taken is in src/components/ui/affectui.sha256. affectUI states these
items are "free and open source (MIT)" (https://www.affectui.com/llms.txt,
read 2026-11-13). No item of affectUI Pro is used or copied.

The registry files carry no licence header and no copyright line, and none
is published at a plain address of the site; the holder's line is added
here when the owner has it from affectUI's licence page. Used under the
MIT License:

MIT License

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

@xterm/xterm (https://github.com/xtermjs/xterm.js)
--------------------------------------------------
The observe-only live terminal viewport (Issue #452 PR 2B, Umbrella #263)
uses `@xterm/xterm` exactly 6.0.0, pinned in package.json and recorded in
pnpm-lock.yaml (integrity sha512-TQwDdQGtwwDt+2cgKDLn0IRaSxYu1tSUjgKarSDkUM0ZNiSRXFpjxEsvc/Zgc5kq5omJ+V0a8/kIM2WD3sMOYg==).
The package has zero runtime dependencies and no install lifecycle scripts;
it is loaded only through the dynamic loader
`src/components/agents/xtermLoader.ts` together with
`@xterm/xterm/css/xterm.css`, and Vite splits it into the `vendor-xterm`
chunk. No `@xterm/addon-fit` or other xterm addon is used. Used under the
MIT License, with the package's own copyright notice:

Copyright (c) 2017-2019, The xterm.js authors (https://github.com/xtermjs/xterm.js)
Copyright (c) 2014-2016, SourceLair Private Company (https://www.sourcelair.com)
Copyright (c) 2012-2013, Christopher Jeffrey (https://github.com/chjj/)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

Inter Variable (https://rsms.me/inter/ via @fontsource-variable/inter)
----------------------------------------------------------------------
Self-hosted Latin variable webfonts (`src/assets/fonts/inter-latin-wght-normal.woff2`,
sha256 `7607354f1c7c3affaa83d5efbc70b35528d5f4a9d2976f5537c21a5ffc9caa90`, and
`src/assets/fonts/inter-latin-wght-italic.woff2`,
sha256 `94073473b0d3759d87f0e7553950f69e296c6def2164c83967e3bce5ea404ade`) are
copyright (c) The Inter Project Authors (Rasmus Andersson) and licensed under
the SIL Open Font License, Version 1.1 (https://scripts.sil.org/OFL).
