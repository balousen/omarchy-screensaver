# Implementation notes

## Preserve ttfx semantics, not terminal machinery

`ttfx` already exposes `Effect::build` and `Effect::next_frame`. Calling those APIs directly preserves effect selection, seeded RNG, anchors, canvas sizing, and the 120 Hz virtual clock. A terminal process, PTY, libghostty, or a terminal state machine would only reinterpret a complete frame that ttfx already computed.

The remaining VT parser is intentionally narrow: cursor positioning, erase, line movement, UTF-8 symbols, and true-color SGR. It places every emitted symbol in one cell because that is ttfx's layout invariant. Applying a general terminal Unicode-width table would change effect geometry.

## Separate simulation from presentation

The application advances ttfx at a fixed 120 Hz and makes the newest changed frame eligible for presentation at up to 120 Hz.

Presentation has three independent gates:

- content actually changed;
- the 120 Hz deadline passed;
- the compositor sent the previous `wl_surface.frame` callback and released the SHM slot.

This keeps effect timing identical while avoiding redundant rasterization and commits.

## Let Wayland own display geometry

One `wlr-layer-shell` overlay is bound to each `wl_output`. All edges are anchored, size is compositor-selected, layer is `Overlay`, exclusive zone is `-1`, and keyboard interactivity is `Exclusive`. Configure and scale events are the only geometry authority.

The largest configured output determines the shared ttfx cell grid. Every output renders that same frame centered in its own buffer. Buffer scale controls physical raster dimensions, so an 18 pt-equivalent font remains the same logical size on HiDPI outputs.

## Keep hot-path ownership explicit

The animation owns one mutable cell vector. The VT parser fills it in place. Each output owns one persistent SHM buffer and one last-presented cell snapshot. The snapshot costs roughly 96 KiB at the benchmark's 182×45 grid but avoids rewriting a 56.25 MiB 5K buffer when only a small cell region changed. The rasterizer owns a glyph bitmap cache keyed by character and scale; no frame-sized image copy sits between stages.

A stable change bit from the VT parser rejects completely unchanged engine output without a second full-grid hash. Catch-up simulation retains only the newest VT frame and defers parsing until a surface is ready to present. The overlay appears opaque with its first frame already drawn, and clipped cell glyphs make incremental redraw byte-identical to a full-frame oracle, and a full-surface Wayland opaque region lets the compositor skip blending the desktop underneath. Rasterization occurs only when a surface can immediately attach and commit its buffer.

## Signals are part of dismissal

SIGINT, SIGTERM, SIGHUP, and SIGQUIT set an atomic dismissal flag. The normal event loop then exits at once, drops Wayland resources, and restores Hyprland cursor visibility. An abrupt default signal handler would bypass the cursor guard.

## A module gets a thread and no imports

A WebAssembly screensaver runs on a thread of its own for each output, asked for one picture at a time over a channel. The Wayland thread never waits for it, so a hang cannot hold up dismissal, and the process exits without joining it. Epoch interruption then ends the hang, and the exit status 1 lets Omarchy show the text effects instead.

wasmtime was picked over wasmi by measuring `modules/embers.rs`: at 480x270 a frame took 0.2 ms compiled and 2.3 ms interpreted, and at 1280x720 1.4 ms and 15.5 ms. That is 4% of a core against 46% at 30 frames a second, for a binary about 9 MB larger.
