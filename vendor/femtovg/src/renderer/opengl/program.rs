use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

use glow::HasContext;

use crate::{bubble_profile as prof, renderer::ShaderType, ErrorKind};

// Bubble: a process-wide, in-memory cache of linked program binaries (`glGetProgramBinary`),
// so a window opened later (Cart Setup, say) makes its programs with `glProgramBinary` instead
// of compiling them again: on an Intel UHD 615 a compile is most of a new window's first
// frame. The key is the GL vendor/renderer/version strings plus the exact shader sources; a
// binary the driver refuses (link status false) is discarded and the program is compiled as
// before. Only where `driver_key` says binaries work (desktop GL 4.1+ or GLES 3.0+ reporting
// at least one binary format; Microsoft's OpenGL-on-D3D12 may report none), and only on
// Windows. `BUBBLE_NO_PROGRAM_CACHE=1` turns it off. Used from the interface thread only.
struct StoredBinary {
    format: u32,
    data: Vec<u8>,
}

fn binaries() -> &'static Mutex<HashMap<String, Arc<StoredBinary>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<StoredBinary>>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// `Some(key part for this driver)` when program binaries can be used in this context.
/// `entry_points`: the loader returned `glGetProgramBinary`, `glProgramBinary` and
/// `glProgramParameteri` (calling an unloaded one would panic). The reason for the decision is
/// queued for the `BUBBLE_DRAW_PROFILE` log.
pub(crate) fn driver_key(context: &glow::Context, entry_points: bool) -> Option<String> {
    let version = context.version();
    let (vendor, renderer, gl_version) = unsafe {
        (
            context.get_parameter_string(glow::VENDOR),
            context.get_parameter_string(glow::RENDERER),
            context.get_parameter_string(glow::VERSION),
        )
    };
    let core = if version.is_embedded {
        version.major >= 3
    } else {
        (version.major, version.minor) >= (4, 1)
    };
    let ext_name = if version.is_embedded {
        "GL_OES_get_program_binary"
    } else {
        "GL_ARB_get_program_binary"
    };
    let ext = context.supported_extensions().contains(ext_name);
    let mut formats = -1;
    let reason = if !cfg!(windows) {
        "not Windows"
    } else if std::env::var_os("BUBBLE_NO_PROGRAM_CACHE").is_some_and(|v| v != "0" && !v.is_empty()) {
        "BUBBLE_NO_PROGRAM_CACHE"
    } else if !(core || ext) {
        "neither GL 4.1 / GLES 3 nor the extension"
    } else if !entry_points {
        "loader did not return the program binary functions"
    } else {
        formats = unsafe { context.get_parameter_i32(glow::NUM_PROGRAM_BINARY_FORMATS) };
        if formats <= 0 {
            "no program binary formats"
        } else {
            ""
        }
    };
    let usable = reason.is_empty();
    crate::bubble_profile::log(format!(
        "gl driver: version \"{gl_version}\" renderer \"{renderer}\" vendor \"{vendor}\"; parsed {}.{}{}; \
         core binary support {core}, {ext_name} {ext}, entry points {entry_points}, binary formats {formats}; \
         program binaries {}",
        version.major,
        version.minor,
        if version.is_embedded { " ES" } else { "" },
        if usable { "usable".to_string() } else { format!("not used ({reason})") },
    ));
    usable.then(|| format!("{vendor}|{renderer}|{gl_version}"))
}

const GLSL_VERSION: &str = "#version 100";

pub struct Shader {
    context: Rc<glow::Context>,
    id: <glow::Context as glow::HasContext>::Shader,
}

impl Shader {
    pub fn new(context: &Rc<glow::Context>, src: &str, kind: u32) -> Result<Self, ErrorKind> {
        let id = unsafe { context.create_shader(kind).unwrap() };

        // Compile
        unsafe {
            context.shader_source(id, src);
            context.compile_shader(id);
        }

        // Validate

        let success = unsafe { context.get_shader_compile_status(id) };
        if !success {
            let error = unsafe { context.get_shader_info_log(id) };

            let name = match kind {
                glow::VERTEX_SHADER => "Vertex stage",
                glow::FRAGMENT_SHADER => "Fragment stage",
                _ => "Shader stage",
            };

            return Err(ErrorKind::ShaderCompileError(format!("{name}: {error}")));
        }

        Ok(Self {
            context: context.clone(),
            id,
        })
    }

    pub fn id(&self) -> <glow::Context as glow::HasContext>::Shader {
        self.id
    }
}

impl Drop for Shader {
    fn drop(&mut self) {
        unsafe {
            self.context.delete_shader(self.id);
        }
    }
}

#[derive(Debug)]
pub struct Program {
    context: Rc<glow::Context>,
    id: <glow::Context as glow::HasContext>::Program,
}

impl Program {
    pub fn new(
        context: &Rc<glow::Context>,
        shaders: &[Shader],
        attrib_locations: &[&str],
        retrievable: bool,
    ) -> Result<Self, ErrorKind> {
        let program = Self {
            context: context.clone(),
            id: unsafe { context.create_program().unwrap() },
        };

        // Bubble: some drivers only allow reading the binary back if asked before the link.
        if retrievable {
            unsafe {
                context.program_binary_retrievable_hint(program.id, true);
            }
        }

        // Attach stages
        for shader in shaders {
            unsafe {
                context.attach_shader(program.id, shader.id());
            }
        }

        for (i, loc) in attrib_locations.iter().enumerate() {
            unsafe {
                context.bind_attrib_location(program.id, i as u32, loc);
            }
        }

        unsafe {
            context.link_program(program.id);
        }

        // Check for error

        let success = unsafe { context.get_program_link_status(program.id) };

        if !success {
            let error = unsafe { context.get_program_info_log(program.id) };

            return Err(ErrorKind::ShaderLinkError(error));
        }

        // Detach stages
        for shader in shaders {
            unsafe {
                context.detach_shader(program.id, shader.id());
            }
        }

        Ok(program)
    }

    /// Bubble: a program from a cached binary; `None` if the driver does not accept it.
    fn from_binary(context: &Rc<glow::Context>, binary: &StoredBinary) -> Option<Self> {
        unsafe {
            let id = context.create_program().ok()?;
            let program = Self {
                context: context.clone(),
                id,
            };
            context.program_binary(
                id,
                &glow::ProgramBinary {
                    buffer: binary.data.clone(),
                    format: binary.format,
                },
            );
            // The drop deletes the program if the link failed.
            context.get_program_link_status(id).then_some(program)
        }
    }

    pub(crate) fn bind(&self) {
        unsafe {
            self.context.use_program(Some(self.id));
        }
    }

    pub(crate) fn unbind(&self) {
        unsafe {
            self.context.use_program(None);
        }
    }

    fn uniform_location(&self, name: &str) -> Option<<glow::Context as glow::HasContext>::UniformLocation> {
        unsafe { self.context.get_uniform_location(self.id, name) }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        unsafe {
            self.context.delete_program(self.id);
        }
    }
}

#[derive(Debug)]
pub struct MainProgram {
    context: Rc<glow::Context>,
    program: Program,
    loc_viewsize: <glow::Context as glow::HasContext>::UniformLocation,
    loc_tex: Option<<glow::Context as glow::HasContext>::UniformLocation>,
    loc_glyphtex: Option<<glow::Context as glow::HasContext>::UniformLocation>,
    loc_frag: Option<<glow::Context as glow::HasContext>::UniformLocation>,
}

impl MainProgram {
    pub(crate) fn new(
        context: &Rc<glow::Context>,
        antialias: bool,
        shader_type: ShaderType,
        with_glyph_texture: bool,
        // Bubble: `Some` when program binaries can be cached (see `driver_key`).
        driver: Option<&str>,
    ) -> Result<Self, ErrorKind> {
        let shader_defs = if antialias { "#define EDGE_AA 1" } else { "" };
        let select_shader_type = format!(
            "#define SELECT_SHADER {}\n{}",
            shader_type.to_u8(),
            if with_glyph_texture {
                "#define ENABLE_GLYPH_TEXTURE"
            } else {
                ""
            }
        );
        let vert_shader_src = format!("{}\n{}\n{}", GLSL_VERSION, shader_defs, include_str!("main-vs.glsl"));
        let frag_shader_src = format!(
            "{}\n{}\n{}\n{}",
            GLSL_VERSION,
            shader_defs,
            select_shader_type,
            include_str!("main-fs.glsl")
        );

        // Bubble: from the binary cache when there is one for this driver and source.
        let key = driver.map(|d| format!("{d}\0{vert_shader_src}\0{frag_shader_src}"));
        let mut cached = None;
        if let Some(key) = &key {
            let found = binaries().lock().ok().and_then(|c| c.get(key).cloned());
            if let Some(binary) = found {
                let start = prof::begin();
                let program = Program::from_binary(context, &binary);
                let loc_viewsize = program.as_ref().and_then(|p| p.uniform_location("viewSize"));
                match (program, loc_viewsize) {
                    (Some(program), Some(loc_viewsize)) => cached = Some((program, loc_viewsize, start)),
                    _ => {
                        prof::PROG_BIN_FAILS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if let Ok(mut c) = binaries().lock() {
                            c.remove(key);
                        }
                    }
                }
            }
        }

        let (program, loc_viewsize, loc_tex, loc_glyphtex, loc_frag) = if let Some((program, loc_viewsize, start)) = cached
        {
            let loc_tex = program.uniform_location("tex");
            let loc_glyphtex = program.uniform_location("glyphtex");
            let loc_frag = program.uniform_location("frag");
            prof::PROG_BIN_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            prof::add(&prof::PROG_BIN_HIT_NANOS, start);
            (program, loc_viewsize, loc_tex, loc_glyphtex, loc_frag)
        } else {
            let start = prof::begin();
            let vert_shader = Shader::new(context, &vert_shader_src, glow::VERTEX_SHADER)?;
            let frag_shader = Shader::new(context, &frag_shader_src, glow::FRAGMENT_SHADER)?;

            let program = Program::new(
                context,
                &[vert_shader, frag_shader],
                &["vertex", "tcoord"],
                key.is_some(),
            )?;

            let loc_viewsize = program.uniform_location("viewSize").unwrap();
            let loc_tex = program.uniform_location("tex");
            let loc_glyphtex = program.uniform_location("glyphtex");
            let loc_frag = program.uniform_location("frag");
            prof::PROG_COMPILED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            prof::add(&prof::PROG_COMPILE_NANOS, start);

            // Profiling only: whatever the driver put off until a first use is paid here.
            if prof::enabled() {
                let finish = prof::begin();
                unsafe {
                    context.finish();
                }
                prof::add(&prof::PROG_FINISH_NANOS, finish);
            }

            // Keep the binary for the windows opened later.
            if let Some(key) = key {
                let store = prof::begin();
                if let Some(binary) = unsafe { context.get_program_binary(program.id) } {
                    if !binary.buffer.is_empty() {
                        if let Ok(mut c) = binaries().lock() {
                            c.insert(
                                key,
                                Arc::new(StoredBinary {
                                    format: binary.format,
                                    data: binary.buffer,
                                }),
                            );
                            prof::PROG_BIN_STORED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
                prof::add(&prof::PROG_BIN_STORE_NANOS, store);
            }
            (program, loc_viewsize, loc_tex, loc_glyphtex, loc_frag)
        };

        Ok(Self {
            context: context.clone(),
            program,
            loc_viewsize,
            loc_tex,
            loc_glyphtex,
            loc_frag,
        })
    }

    pub(crate) fn set_tex(&self, tex: i32) {
        unsafe {
            self.context.uniform_1_i32(self.loc_tex.as_ref(), tex);
        }
    }

    pub(crate) fn set_glyphtex(&self, tex: i32) {
        unsafe {
            self.context.uniform_1_i32(self.loc_glyphtex.as_ref(), tex);
        }
    }

    pub(crate) fn set_view(&self, view: [f32; 2]) {
        unsafe {
            self.context.uniform_2_f32_slice(Some(&self.loc_viewsize), &view);
        }
    }

    pub(crate) fn set_config(&self, config: &[f32]) {
        unsafe {
            self.context.uniform_4_f32_slice(self.loc_frag.as_ref(), config);
        }
    }

    pub(crate) fn bind(&self) {
        self.program.bind();
    }

    pub(crate) fn unbind(&self) {
        self.program.unbind();
    }
}
