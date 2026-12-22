// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

use std::{num::NonZeroU32, sync::Arc};

use crate::winit_compat::WindowSurfaceSizeExt;
use glutin::{
    config::GlConfig,
    context::{ContextApi, ContextAttributesBuilder},
    display::GetGlDisplay,
    prelude::*,
    surface::{SurfaceAttributesBuilder, WindowSurface},
};
use i_slint_core::{graphics::RequestedOpenGLVersion, platform::PlatformError};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

pub struct OpenGLContext {
    // Bubble: counted while alive (`crate::live`).
    _live: crate::live::Counted,
    // Bubble: this window's own number, to tell whose surface the context is current on
    // (`CURRENT_SURFACE`): on Windows one context draws every window (see `KEPT`).
    id: usize,
    context: std::rc::Rc<glutin::context::PossiblyCurrentContext>,
    surface: glutin::surface::Surface<glutin::surface::WindowSurface>,
    winit_window: Arc<winit::window::Window>,
}

unsafe impl i_slint_renderer_femtovg::opengl::OpenGLInterface for OpenGLContext {
    fn ensure_current(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Bubble: current on this window's surface, not just current: the context may be
        // shared with other windows (Windows, `KEPT`).
        if CURRENT_SURFACE.get() != self.id || !self.context.is_current() {
            CURRENT_SURFACE.set(0);
            self.context.make_current(&self.surface).map_err(|glutin_error| -> PlatformError {
                format!("FemtoVG: Error making context current: {glutin_error}").into()
            })?;
            CURRENT_SURFACE.set(self.id);
        }
        Ok(())
    }
    fn swap_buffers(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.winit_window.pre_present_notify();

        self.surface.swap_buffers(&self.context).map_err(|glutin_error| -> PlatformError {
            format!("FemtoVG: Error swapping buffers: {glutin_error}").into()
        })?;

        Ok(())
    }

    fn resize(
        &self,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.ensure_current()?;
        self.surface.resize(&self.context, width, height);

        Ok(())
    }

    fn get_proc_address(&self, name: &std::ffi::CStr) -> *const std::ffi::c_void {
        self.context.display().get_proc_address(name)
    }
}

// Bubble: a closing window lets the context go from its surface (which is about to be
// destroyed) while that surface still exists; a shared context lives on for the others.
impl Drop for OpenGLContext {
    fn drop(&mut self) {
        if CURRENT_SURFACE.get() == self.id {
            CURRENT_SURFACE.set(0);
            if self.context.is_current() {
                let _ = self.context.make_not_current_in_place();
            }
        }
    }
}

thread_local! {
    // Bubble: the window whose surface the context was last made current on (0: none).
    static CURRENT_SURFACE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static NEXT_ID: std::cell::Cell<usize> = const { std::cell::Cell::new(1) };
}

// Bubble (B-114): on Windows the OpenGL configuration and context are made once, for the
// first window, and every later window draws with that same context on its own surface.
// The Intel driver on the Go 3 never gave back the GPU memory of a deleted context: each
// window opened and closed left 16 MB (200 bare contexts made and deleted: 3.2 GB), until
// after about 170 windows no context could be made and no window opened. A context made
// for each window, as Slint does, is never deleted now. `forget_kept_context` lets a
// window rebuilt after drawing failures start from a fresh one.
#[cfg(target_os = "windows")]
thread_local! {
    static KEPT_CONFIG: std::cell::RefCell<Option<glutin::config::Config>> =
        const { std::cell::RefCell::new(None) };
    static KEPT: std::cell::RefCell<Option<std::rc::Rc<glutin::context::PossiblyCurrentContext>>> =
        const { std::cell::RefCell::new(None) };
}

/// Bubble: the next window makes a fresh configuration and context (after drawing failures,
/// in case the kept context is the trouble). Windows still using the old one keep it.
pub(crate) fn forget_kept_context() {
    #[cfg(target_os = "windows")]
    {
        KEPT.with(|k| k.borrow_mut().take());
        KEPT_CONFIG.with(|k| k.borrow_mut().take());
    }
}

impl OpenGLContext {
    pub(crate) fn new_context(
        window_attributes: winit::window::WindowAttributes,
        active_event_loop: &winit::event_loop::ActiveEventLoop,
        requested_opengl_version: Option<RequestedOpenGLVersion>,
    ) -> Result<(Arc<winit::window::Window>, Self), PlatformError> {
        let config_template_builder = glutin::config::ConfigTemplateBuilder::new();

        // On macOS, there's only one GL config and that's initialized based on the values in the config template
        // builder. So if that one has transparency enabled, it'll show up in the config, and will be set on the
        // context later. So we must enable it here, there's no way of enabling it later.
        // On EGL/GLX/WGL there are system provided configs that may or may not support transparency. Here in case
        // the system doesn't support transparency, we want to fall back to a config that doesn't - better than not
        // rendering anything at all. So we don't want to limit the configurations we get to see early on.
        // Commented out due to https://github.com/rust-windowing/glutin/issues/1640
        #[cfg(target_os = "macos")]
        let config_template_builder = config_template_builder.with_transparency(true);

        let display_builder = glutin_winit::DisplayBuilder::new()
            .with_preference(glutin_winit::ApiPreference::FallbackEgl)
            .with_window_attributes(Some(window_attributes.clone()));
        let config_picker = |it: Box<dyn Iterator<Item = glutin::config::Config> + '_>| {
            it.reduce(|accum, config| {
                let transparency_check = config.supports_transparency().unwrap_or(false)
                    & !accum.supports_transparency().unwrap_or(false);

                if transparency_check || config.num_samples() < accum.num_samples() {
                    config
                } else {
                    accum
                }
            })
            .expect("internal error: Could not find any matching GL configuration")
        };
        // Bubble: on Windows the display and its configuration are made once, for the first
        // window, and every later window is made for that same configuration. Making them
        // again for each window had glutin make a hidden window and a throwaway OpenGL
        // context each time (to load WGL's extra functions), destroying the window while
        // that context was still current; after a few hundred windows the Intel driver on
        // the Go 3 could make no more contexts at all (B-114).
        #[cfg(target_os = "windows")]
        let kept = KEPT_CONFIG.with(|k| k.borrow().clone());
        #[cfg(not(target_os = "windows"))]
        let kept: Option<glutin::config::Config> = None;
        let (window, gl_config) = match kept {
            Some(gl_config) => {
                let window = glutin_winit::finalize_window(
                    active_event_loop,
                    window_attributes.clone(),
                    &gl_config,
                )
                .map_err(|winit_os_error| {
                    format!("Error creating a window for OpenGL rendering: {winit_os_error}")
                })?;
                (Some(window), gl_config)
            }
            None => {
                let (window, gl_config) = display_builder
                    .build(active_event_loop, config_template_builder, config_picker)
                    .map_err(|glutin_err| {
                        format!(
                            "Error creating OpenGL display ({:?}) with glutin: {}",
                            active_event_loop.display_handle(),
                            glutin_err
                        )
                    })?;
                #[cfg(target_os = "windows")]
                KEPT_CONFIG.with(|k| *k.borrow_mut() = Some(gl_config.clone()));
                (window, gl_config)
            }
        };

        let gl_display = gl_config.display();

        let raw_window_handle = window
            .as_ref()
            .map(|w| w.window_handle())
            .transpose()
            .map_err(|err| {
                format!(
                    "Failed to retrieve a window handle while creating an OpenGL display: {err:?}"
                )
            })?
            .map(|h| h.as_raw());

        let requested_opengl_version =
            requested_opengl_version.unwrap_or(RequestedOpenGLVersion::OpenGLES(Some((2, 0))));
        let preferred_context_attributes = match requested_opengl_version {
            RequestedOpenGLVersion::OpenGL(version) => {
                let version =
                    version.map(|(major, minor)| glutin::context::Version { major, minor });
                ContextAttributesBuilder::new()
                    .with_context_api(ContextApi::OpenGl(version))
                    .build(raw_window_handle)
            }
            RequestedOpenGLVersion::OpenGLES(version) => {
                let version =
                    version.map(|(major, minor)| glutin::context::Version { major, minor });

                ContextAttributesBuilder::new()
                    .with_context_api(ContextApi::Gles(version))
                    .build(raw_window_handle)
            }
        };

        let fallback_context_attributes = ContextAttributesBuilder::new().build(raw_window_handle);

        // Bubble: the kept context, if there is one (Windows, see `KEPT`).
        #[cfg(target_os = "windows")]
        let kept_context = KEPT.with(|k| k.borrow().clone());
        #[cfg(not(target_os = "windows"))]
        let kept_context: Option<std::rc::Rc<glutin::context::PossiblyCurrentContext>> = None;
        // Bubble: test aid, `BUBBLE_TEST_FAIL_GL_AFTER=n`: every window after the first n
        // fails as the Go 3's did once its driver ran out (B-114), to test what the app
        // does when a window cannot be made.
        if let Some(n) = std::env::var("BUBBLE_TEST_FAIL_GL_AFTER").ok().and_then(|n| n.parse::<usize>().ok())
            && NEXT_ID.get() > n
        {
            return Err("Cannot create OpenGL context: test failure (BUBBLE_TEST_FAIL_GL_AFTER)".into());
        }
        let not_current_gl_context = match kept_context {
            Some(_) => None,
            None => Some(unsafe {
                gl_display
                    .create_context(&gl_config, &preferred_context_attributes)
                    .or_else(|_| {
                        gl_display.create_context(&gl_config, &fallback_context_attributes)
                    })
                    .map_err(|glutin_err| format!("Cannot create OpenGL context: {glutin_err}"))?
            }),
        };

        let window = match window {
            Some(window) => window,
            None => glutin_winit::finalize_window(active_event_loop, window_attributes, &gl_config)
                .map_err(|winit_os_error| {
                    format!("Error finalizing window for OpenGL rendering: {winit_os_error}")
                })?,
        };

        let raw_window_handle = window.window_handle().map_err(|err| {
            format!("Failed to retrieve a window handle for window we just created: {err:?}")
        })?;

        let size: winit::dpi::PhysicalSize<u32> = window.surface_size();

        let width: std::num::NonZeroU32 = size.width.try_into().map_err(|_| {
            format!(
                "Attempting to create an OpenGL window surface with an invalid width: {}",
                size.width
            )
        })?;
        let height: std::num::NonZeroU32 = size.height.try_into().map_err(|_| {
            format!(
                "Attempting to create an OpenGL window surface with an invalid height: {}",
                size.height
            )
        })?;

        let attrs = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            raw_window_handle.as_raw(),
            width,
            height,
        );

        let surface = unsafe {
            gl_display.create_window_surface(&gl_config, &attrs).map_err(|glutin_err| {
                format!("Error creating OpenGL Window surface: {glutin_err}")
            })?
        };

        CURRENT_SURFACE.set(0);
        let context = match (not_current_gl_context, kept_context) {
            (Some(not_current), _) => {
                let context = std::rc::Rc::new(not_current.make_current(&surface)
                    .map_err(|glutin_error: glutin::error::Error| -> PlatformError {
                        format!("FemtoVG Renderer: Failed to make newly created OpenGL context current: {glutin_error}")
                    .into()
                })?);
                crate::live::GL_CONTEXTS_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                #[cfg(target_os = "windows")]
                KEPT.with(|k| *k.borrow_mut() = Some(context.clone()));
                context
            }
            (None, Some(kept)) => {
                kept.make_current(&surface).map_err(|glutin_error| -> PlatformError {
                    format!("FemtoVG Renderer: Failed to make the OpenGL context current on a new window: {glutin_error}")
                        .into()
                })?;
                kept
            }
            (None, None) => unreachable!("a context is made when none is kept"),
        };
        let id = NEXT_ID.get();
        NEXT_ID.set(id + 1);
        CURRENT_SURFACE.set(id);

        // Align the GL layer to the top-left, so that resizing only invalidates the bottom/right
        // part of the window.
        #[cfg(target_os = "macos")]
        if let raw_window_handle::RawWindowHandle::AppKit(raw_window_handle::AppKitWindowHandle {
            ns_view,
            ..
        }) = window
            .window_handle()
            .map_err(|e| {
                format!(
                    "Error obtaining window handle to adjust nsview layer contents placement: {e}"
                )
            })?
            .as_raw()
        {
            let ns_view: &objc2_app_kit::NSView = unsafe { ns_view.cast().as_ref() };
            ns_view.setLayerContentsPlacement(objc2_app_kit::NSViewLayerContentsPlacement::TopLeft);
        }

        // Try to default to vsync and ignore if the driver doesn't support it.
        surface
            .set_swap_interval(
                &context,
                glutin::surface::SwapInterval::Wait(NonZeroU32::new(1).unwrap()),
            )
            .ok();

        let window = Arc::new(window);

        Ok((
            window.clone(),
            Self {
                _live: crate::live::Counted::new(&crate::live::GL_CONTEXTS),
                id,
                context,
                surface,
                winit_window: window,
            },
        ))
    }
}
