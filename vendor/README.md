# Vendored crates

`i-slint-renderer-femtovg` is Slint's renderer at 1.18.1, unchanged apart from the lines
marked `Bubble:`:

- `itemrenderer.rs`: item origins, sizes, border widths and text baselines land on whole
  device pixels at every display scale. A conic gradient starts at the top, as Slint
  documents it (femtovg starts on the right).
- `itemrenderer.rs` (`render_into_layer`): a layer's contents are drawn from a whole-pixel
  origin (`round`, the same function the blit uses), so a fractional layer origin (a shadow
  of 18 px at 125 % or 175 %, say) no longer puts everything in the layer half a pixel off.
- `lib.rs`: no flush before the BeforeRendering notifier (Bubble's notifier never draws;
  the flush was an extra GPU submission every frame).
- `wgpu.rs`: vsync pacing from the first frame and at most one frame queued.
- `draw_profile.rs` (new file), `lib.rs` (`internal_render_with_post_callback`: frame, flush
  and present timers), `itemrenderer.rs` (timers in `draw_rectangle`, `draw_border_rectangle`,
  `draw_image`, `draw_image_direct`, `draw_text`, `draw_text_input`, `draw_string`,
  `draw_glyph_run`, `draw_path`, `draw_box_shadow`, `visit_clip`, `render_and_blend_layer`),
  `images.rs` (`new_from_image`): measurement only. With `BUBBLE_DRAW_PROFILE=1` a frame
  over 16 ms is logged as one line split by kind of work (`draw_profile::LOG_HOOK`, set by the
  app through `i_slint_backend_winit::femtovg_draw_profile`). Off, each point is one
  `OnceLock` read.

`i-slint-backend-winit` is Slint's winit backend at 1.18.1, unchanged apart from the lines
marked `Bubble:`:

- `lib.rs` (`live`), `winitwindowadapter.rs` (`_live`), `renderer/femtovg/glcontext.rs`
  (`_live`): counts of window adapters and OpenGL window surfaces alive, and OpenGL
  contexts ever made,
  for the soak's health line (B-114: windows stopped opening after 1.5 h).
- `renderer/femtovg/glcontext.rs` (`KEPT`, `KEPT_CONFIG`, `CURRENT_SURFACE`, `Drop`),
  `renderer/femtovg.rs` and `winitwindowadapter.rs` (`forget_kept_context`): on Windows one
  OpenGL configuration and one context are made for the first window and every later
  window draws with them on its own surface; the context is made current per surface, and
  a closing window lets go of it while its surface still exists. The Intel driver on the
  Go 3 kept 16 MB of GPU memory for every context made and deleted (200 bare contexts:
  3.2 GB), so after about 170 tool windows no context could be made and no window opened
  (B-114). A window rebuilt after drawing failures starts from a fresh context.
  Test aid `BUBBLE_TEST_FAIL_GL_AFTER=n`: every window after the first n fails to be made.
  `lib.rs` (`let_go_of_kept_graphics`): the app lets go of the kept context once its event
  loop ends, so it goes with the last window rather than in process teardown. The kept
  configuration assumes the first window (the main window) lives longest. On macOS one
  context per window stays; the only change there is a context made not current before
  it is deleted.
- `lib.rs` (`FIRST_SHOW_HOOK`), `winitwindowadapter.rs` (`set_visibility`): the app is
  called just before each winit window is first shown (every window, also when remade), so
  Bubble can show its main window already maximised in one step (winit shows a window,
  then maximises it); the app's hook acts only once, for the main window.
- `muda.rs`: when the menu bar keeps its layout, its native items are updated in place
  instead of the menu being rebuilt. The rebuild turned drawing off for the whole window
  on Windows (WM_SETREDRAW), which flashed it when drawn through Direct3D 12. When only
  a submenu's contents change (backup list, Open Recent, an unusual grid size), the
  top-level menus are emptied and refilled instead (`refill_submenus`, with
  `generate_menu_entry` moved to module level), again without WM_SETREDRAW.
- `event_loop.rs` (`about_to_wait`) and `lib.rs` (`LOG_HOOK`): a window that fails to be
  created while the app is running is written to the app's log (through `LOG_HOOK`)
  instead of being kept as a loop error returned at exit; Bubble gives up on a tool
  window that never appears.
- `draw_failure.rs` (new file), `winitwindowadapter.rs` (`draw`, `draw_frame`,
  `draw_failed`, `recreate_graphics`, `ensure_window`), `event_loop.rs` (`window_event`),
  `lib.rs` (`DRAW_TROUBLE_HOOK`, `FAIL_DRAW_HOOK`): once the first frame has been presented,
  a drawing error (or any error from handling a window event) no longer ends the event loop.
  It is logged once per kind, the frame is skipped and drawing is retried after 0.1 s,
  0.2 s ... 2 s. After 3 failures in a row the window's renderer, surface and window are
  dropped and created again (the Wayland hide path: `suspend`, then `ensure_window` on the
  loop's next turn), at most 3 times quickly (waits 1 s, 3 s, 8 s), then once a minute;
  `DRAW_TROUBLE_HOOK` tells the app about a rebuilt window (`Recreated`, its handle
  changed), `GaveUp` (3 rebuilds did not help; retries go on every 5 s) and `Recovered`.
  Before the first frame of the run the old behaviour stays, so the app can still relaunch
  with the other renderer at start-up. `FAIL_DRAW_HOOK` is the test aid behind
  `BUBBLE_TEST_FAIL_DRAW`. `MAY_RECREATE_HOOK` lets the app put a rebuild off (a menu is
  open). A rebuilt window keeps its maximised state and, if it was minimised, no position.
  A window not created again after 4 looks raises `GaveUp`; one that exists although
  creation errored late is treated as created.
- `frame_throttle.rs`: the first frame after a quiet spell is drawn at once instead of a
  refresh interval later; the timer redraws only when something is waiting.

- `itemrenderer.rs` (colorize): a plain-colour `colorize` is applied as an image tint
  when the image is drawn (`Paint::image_tint`), instead of rendering a coloured copy
  into a texture first; that render-to-texture glitched and then broke presentation on
  Qualcomm's OpenGL-on-Direct3D 12 (Surface Pro X). Bubble's tinted images (icons, the
  waveform) are drawn white, so the tint colours them exactly. Gradients keep the
  original path.

- `lib.rs` (`femtovg_draw_profile`): re-exports the femtovg renderer's `draw_profile` so the
  app can set its log hook (measurement only).

When upgrading Slint, copy in the new version of the crate and reapply those lines.

`femtovg` is femtovg at 0.27.0, without its book and tests, and unchanged apart from
`src/renderer/opengl.rs` (marked `Bubble:`): it compiled all 16 shader programs for every
new window, 300 ms or more on some drivers. They now compile when first used.
`src/lib.rs` (`bubble_profile`), `src/text.rs`, `src/renderer/opengl.rs`: measurement-only
counters for `BUBBLE_DRAW_PROFILE` (glyphs rasterised and their time, atlas uploads and
atlases, swash time, program build / binary / first-use / `glFinish` times, texture, update and
framebuffer creation, GL `render` time).
Two process-wide, in-memory caches for the first frame of a new GL context (Windows only, same
pixels; `BUBBLE_NO_PROGRAM_CACHE=1`, `BUBBLE_NO_GLYPH_CACHE=1` turn the caches off and `BUBBLE_SHADER_PREWARM=1` turns the (default off) start-up prewarm on
turn them off): linked program binaries (`src/renderer/opengl/program.rs`: `driver_key`,
`MainProgram::new`; only on desktop GL 4.1+ / GLES 3.0+, or with GL_ARB_get_program_binary /
GL_OES_get_program_binary, when the loader returns the three binary functions and the driver
reports a binary format; the decision and its reason are logged once per context under
`BUBBLE_DRAW_PROFILE`, a refused
binary falls back to compiling), with the first context building every program ahead
(`opengl.rs`: `prewarm_programs`); and rasterised swash glyph bitmaps, 4 MB, least recently
used out (`src/text.rs`: `swash_cache`, `render_glyph_swash`; `text/font.rs`: `data_ref`).

Slint 1.18 pins this version of femtovg; upgrade the two together.
