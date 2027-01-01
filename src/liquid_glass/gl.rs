//! Native OpenGL 3.3 / ES 3.0 Liquid Glass renderer built on `glow` and Slint's
//! `BorrowedOpenGLTextureBuilder`.
//!
//! - Adapts the lens shader from `bilalgursen/liquid-glass`
//!   (`controls/glass/runtime.ts`, commit `240f035`, MIT).
//! - Saves and restores all OpenGL state via `GlStateGuard` so Slint's `femtovg`
//!   renderer never observes modified bindings.
//! - Uses ping-pong FBO textures per surface slot plus a 1-frame deferred
//!   deletion graveyard so `femtovg` never samples a freed texture ID.
//! - Never reads back video frames (`glReadPixels` is never called).

use std::collections::HashMap;
use std::num::NonZeroU32;

use glow::HasContext;
use slint::{BorrowedOpenGLTextureBuilder, BorrowedOpenGLTextureOrigin, Image};

use super::physics::{saturate, sd_box, smoothstep, SHADER_DPR_REF};
use super::shaders::{with_version, CONTROL_FRAGMENT_BODY, CONTROL_VERTEX_BODY};

/// Saves all OpenGL state the lens passes touch and restores it on Drop, so
/// femtovg never observes a changed binding, capability, blend or pixel-store
/// setting. (The element-array binding lives in the VAO, restored with it.)
struct GlStateGuard<'a> {
    gl: &'a glow::Context,
    draw_fbo: u32,
    read_fbo: u32,
    program: u32,
    vao: u32,
    vbo: u32,
    ubo: u32,
    ubo0: u32,
    active_tex: u32,
    tex0: u32,
    viewport: [i32; 4],
    scissor_box: [i32; 4],
    blend: bool,
    blend_func: [i32; 4],
    blend_eq: [i32; 2],
    color_mask: [bool; 4],
    scissor: bool,
    depth: bool,
    stencil: bool,
    cull: bool,
    unpack_align: i32,
    unpack_row_len: i32,
}

impl<'a> GlStateGuard<'a> {
    unsafe fn capture(gl: &'a glow::Context) -> Self {
        unsafe {
            let geti = |p| gl.get_parameter_i32(p);
            let active_tex = geti(glow::ACTIVE_TEXTURE) as u32;
            gl.active_texture(glow::TEXTURE0);
            let tex0 = geti(glow::TEXTURE_BINDING_2D) as u32;
            gl.active_texture(active_tex);
            let mut viewport = [0i32; 4];
            gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
            let mut scissor_box = [0i32; 4];
            gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor_box);
            let mut mask = [0i32; 4];
            gl.get_parameter_i32_slice(glow::COLOR_WRITEMASK, &mut mask);
            Self {
                gl,
                draw_fbo: geti(glow::DRAW_FRAMEBUFFER_BINDING) as u32,
                read_fbo: geti(glow::READ_FRAMEBUFFER_BINDING) as u32,
                program: geti(glow::CURRENT_PROGRAM) as u32,
                vao: geti(glow::VERTEX_ARRAY_BINDING) as u32,
                vbo: geti(glow::ARRAY_BUFFER_BINDING) as u32,
                ubo: geti(glow::UNIFORM_BUFFER_BINDING) as u32,
                ubo0: gl.get_parameter_indexed_i32(glow::UNIFORM_BUFFER_BINDING, 0) as u32,
                active_tex,
                tex0,
                viewport,
                scissor_box,
                blend: gl.is_enabled(glow::BLEND),
                blend_func: [
                    geti(glow::BLEND_SRC_RGB),
                    geti(glow::BLEND_DST_RGB),
                    geti(glow::BLEND_SRC_ALPHA),
                    geti(glow::BLEND_DST_ALPHA),
                ],
                blend_eq: [geti(glow::BLEND_EQUATION_RGB), geti(glow::BLEND_EQUATION_ALPHA)],
                color_mask: mask.map(|m| m != 0),
                scissor: gl.is_enabled(glow::SCISSOR_TEST),
                depth: gl.is_enabled(glow::DEPTH_TEST),
                stencil: gl.is_enabled(glow::STENCIL_TEST),
                cull: gl.is_enabled(glow::CULL_FACE),
                unpack_align: geti(glow::UNPACK_ALIGNMENT),
                unpack_row_len: geti(glow::UNPACK_ROW_LENGTH),
            }
        }
    }
}

impl Drop for GlStateGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let gl = self.gl;
            let fbo = |id: u32| NonZeroU32::new(id).map(glow::NativeFramebuffer);
            let buf = |id: u32| NonZeroU32::new(id).map(glow::NativeBuffer);
            let tex = |id: u32| NonZeroU32::new(id).map(glow::NativeTexture);
            let set = |cap, on: bool| if on { gl.enable(cap) } else { gl.disable(cap) };
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, fbo(self.draw_fbo));
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, fbo(self.read_fbo));
            let [x, y, w, h] = self.viewport;
            gl.viewport(x, y, w, h);
            let [x, y, w, h] = self.scissor_box;
            gl.scissor(x, y, w, h);
            gl.use_program(NonZeroU32::new(self.program).map(glow::NativeProgram));
            gl.bind_vertex_array(NonZeroU32::new(self.vao).map(glow::NativeVertexArray));
            gl.bind_buffer(glow::ARRAY_BUFFER, buf(self.vbo));
            gl.bind_buffer_base(glow::UNIFORM_BUFFER, 0, buf(self.ubo0));
            gl.bind_buffer(glow::UNIFORM_BUFFER, buf(self.ubo));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, tex(self.tex0));
            gl.active_texture(self.active_tex);
            set(glow::BLEND, self.blend);
            let [s_rgb, d_rgb, s_a, d_a] = self.blend_func.map(|v| v as u32);
            gl.blend_func_separate(s_rgb, d_rgb, s_a, d_a);
            gl.blend_equation_separate(self.blend_eq[0] as u32, self.blend_eq[1] as u32);
            let [r, g, b, a] = self.color_mask;
            gl.color_mask(r, g, b, a);
            set(glow::SCISSOR_TEST, self.scissor);
            set(glow::DEPTH_TEST, self.depth);
            set(glow::STENCIL_TEST, self.stencil);
            set(glow::CULL_FACE, self.cull);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, self.unpack_align);
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, self.unpack_row_len);
        }
    }
}

fn compile_program(gl: &glow::Context, vs_src: &str, fs_src: &str) -> Result<glow::Program, String> {
    unsafe {
        let vs = gl.create_shader(glow::VERTEX_SHADER)?;
        gl.shader_source(vs, vs_src);
        gl.compile_shader(vs);
        if !gl.get_shader_compile_status(vs) {
            let log = gl.get_shader_info_log(vs);
            gl.delete_shader(vs);
            return Err(format!("vertex shader compile failed: {log}"));
        }
        let fs = gl.create_shader(glow::FRAGMENT_SHADER)?;
        gl.shader_source(fs, fs_src);
        gl.compile_shader(fs);
        if !gl.get_shader_compile_status(fs) {
            let log = gl.get_shader_info_log(fs);
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            return Err(format!("fragment shader compile failed: {log}"));
        }
        let prog = gl.create_program()?;
        gl.attach_shader(prog, vs);
        gl.attach_shader(prog, fs);
        gl.link_program(prog);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !gl.get_program_link_status(prog) {
            let log = gl.get_program_info_log(prog);
            gl.delete_program(prog);
            return Err(format!("program link failed: {log}"));
        }
        Ok(prog)
    }
}

/// Double-buffered RGBA8 render target for a single glass surface slot.
/// Alternating `phase` ensures Slint's `BorrowedOpenGLTexture` always sees a
/// fresh texture ID whenever updated, while keeping old textures alive for 1 frame.
pub struct PingPongTarget {
    fbo: glow::Framebuffer,
    tex: [glow::Texture; 2],
    w: u32,
    h: u32,
    phase: usize,
    // Same dimensions and lifetime as the target. Never borrowed by Slint.
    back: Option<(glow::Texture, Backdrop)>,
}

impl PingPongTarget {
    unsafe fn new(gl: &glow::Context, w: u32, h: u32) -> Result<Self, String> {
        let w = w.max(2);
        let h = h.max(2);
        unsafe {
            let fbo = gl.create_framebuffer()?;
            let mut tex = [gl.create_texture()?, gl.create_texture()?];
            for t in &mut tex {
                gl.bind_texture(glow::TEXTURE_2D, Some(*t));
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w as i32,
                    h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
            }
            Ok(Self { fbo, tex, w, h, phase: 0, back: None })
        }
    }

    unsafe fn resize_if_needed(
        &mut self,
        gl: &glow::Context,
        w: u32,
        h: u32,
        graveyard: &mut Vec<glow::Texture>,
    ) -> Result<(), String> {
        let w = w.max(2);
        let h = h.max(2);
        if self.w == w && self.h == h {
            return Ok(());
        }
        unsafe {
            if let Some((tex, _)) = self.back.take() {
                gl.delete_texture(tex);
            }
            for slot in &mut self.tex {
                let old = *slot;
                let fresh = gl.create_texture()?;
                gl.bind_texture(glow::TEXTURE_2D, Some(fresh));
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w as i32,
                    h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                *slot = fresh;
                graveyard.push(old);
            }
        }
        self.w = w;
        self.h = h;
        Ok(())
    }

    fn next_draw_texture(&mut self) -> glow::Texture {
        self.phase ^= 1;
        self.tex[self.phase]
    }

    fn to_slint_image(&self, tex: glow::Texture) -> Image {
        let id = tex.0;
        unsafe {
            BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(id, [self.w, self.h].into())
                .origin(BorrowedOpenGLTextureOrigin::BottomLeft)
                .build()
        }
    }

    unsafe fn destroy(self, gl: &glow::Context) {
        unsafe {
            if let Some((tex, _)) = self.back {
                gl.delete_texture(tex);
            }
            gl.delete_framebuffer(self.fbo);
            gl.delete_texture(self.tex[0]);
            gl.delete_texture(self.tex[1]);
        }
    }
}

/// Static raster inputs only. Animated position, press and fill never invalidate the cache.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Backdrop {
    Tabs { pad: f32, count: usize, well: [f32; 4], tick: [f32; 4] },
    Switch { rect: [f32; 4], color: [f32; 4] },
}

impl Backdrop {
    fn rasterize(self, buf: &mut Vec<u8>, w: u32, h: u32) {
        match self {
            Self::Tabs { pad, count, well, tick } => {
                rasterize_tabs_well_bottom_up(buf, w, h, pad, count, well, tick);
            }
            Self::Switch { rect, color } => rasterize_switch_bottom_up(buf, w, h, rect, color),
        }
    }
}

/// Parameters for one control lens draw (slider, switch, tabs).
#[derive(Debug, Clone)]
pub struct ControlDrawParams {
    pub width: u32,
    pub height: u32,
    pub unit: f32,
    pub dpr: f32,
    pub center: [f32; 2],
    pub stretch: [f32; 2],
    pub half: [f32; 2],
    pub radius: f32,
    pub bevel: f32,
    pub refract: f32,
    pub shift: [f32; 2],
    pub mag: f32,
    pub disp: f32,
    pub blur_c: f32,
    pub blur_e: f32,
    pub surface: [f32; 3],
    pub top_refl: f32,
    pub frost_center: [f32; 3],
    pub frost_edge: [f32; 3],
    pub frost: f32,
    pub inner: f32,
    pub light_dir: [f32; 2],
    pub light_mix: f32,
    pub rim: f32,
    pub caustic: f32,
    pub pointer_light: [f32; 4],
    pub lens_on: f32,
    pub backdrop: Option<Backdrop>,
    pub fill: f32,
    pub fill_color: [f32; 4],
    pub track_color: [f32; 4],
    /// Slider left, width and height in physical pixels.
    pub track: [f32; 3],
    pub sh_soft: f32,
    pub sh_off: f32,
    pub sh_op: f32,
}

struct ControlProgram {
    prog: glow::Program,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    ubo: glow::Buffer,
    offsets: HashMap<String, usize>,
    block: Vec<f32>,
    u_back: Option<glow::UniformLocation>,
}

pub struct LiquidGlassGl {
    gl: glow::Context,
    ctrl: ControlProgram,
    empty_tex: glow::Texture,
    scratch: Vec<u8>,
    targets: HashMap<&'static str, PingPongTarget>,
    graveyard: Vec<glow::Texture>,
    prev_graveyard: Vec<glow::Texture>,
}

impl LiquidGlassGl {
    pub unsafe fn new<F>(loader: F) -> Result<Self, String>
    where
        F: FnMut(&std::ffi::CStr) -> *const std::ffi::c_void,
    {
        let gl = unsafe { glow::Context::from_loader_function_cstr(loader) };
        let (ctrl, empty_tex) = {
            let _guard = unsafe { GlStateGuard::capture(&gl) };
            let is_es = gl.version().is_embedded;
            let ctrl = unsafe { Self::build_control_program(&gl, is_es)? };
            let empty_tex = unsafe { Self::make_rgba_tex(&gl, 2, 2, &[0u8; 16], false)? };
            (ctrl, empty_tex)
        };

        Ok(Self {
            gl,
            ctrl,
            empty_tex,
            scratch: Vec::new(),
            targets: HashMap::new(),
            graveyard: Vec::new(),
            prev_graveyard: Vec::new(),
        })
    }

    unsafe fn build_control_program(gl: &glow::Context, is_es: bool) -> Result<ControlProgram, String> {
        let vs = with_version(is_es, CONTROL_VERTEX_BODY);
        let fs = with_version(is_es, CONTROL_FRAGMENT_BODY);
        let prog = compile_program(gl, &vs, &fs)?;
        unsafe {
            let vao = gl.create_vertex_array()?;
            let vbo = gl.create_buffer()?;
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            // Exact quad from `controls/glass/runtime.ts:118`
            let quad: [f32; 24] = [
                -1.0, 1.0, 0.0, 1.0, -1.0, -1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, -1.0, -1.0, 0.0,
                0.0, 1.0, -1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0,
            ];
            let bytes = std::slice::from_raw_parts(quad.as_ptr() as *const u8, std::mem::size_of_val(&quad));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STATIC_DRAW);
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 16, 0);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 16, 8);

            let block_idx = gl
                .get_uniform_block_index(prog, "Lens")
                .ok_or_else(|| "Lens uniform block missing".to_string())?;
            gl.uniform_block_binding(prog, block_idx, 0);
            let data_size = gl.get_active_uniform_block_parameter_i32(
                prog,
                block_idx,
                glow::UNIFORM_BLOCK_DATA_SIZE,
            ) as usize;
            let float_len = (data_size / 4).max(56);

            let count = gl.get_active_uniforms(prog);
            let mut offsets = HashMap::new();
            for i in 0..count {
                if let Some(active) = gl.get_active_uniform(prog, i) {
                    let off = gl.get_active_uniforms_parameter(prog, &[i], glow::UNIFORM_OFFSET);
                    if let Some(&byte_off) = off.first() {
                        if byte_off >= 0 {
                            let name = active.name.trim_start_matches("Lens.").to_string();
                            offsets.insert(name, (byte_off as usize) / 4);
                        }
                    }
                }
            }
            let ubo = gl.create_buffer()?;
            gl.bind_buffer(glow::UNIFORM_BUFFER, Some(ubo));
            gl.buffer_data_size(glow::UNIFORM_BUFFER, (float_len * 4) as i32, glow::DYNAMIC_DRAW);

            let u_back = gl.get_uniform_location(prog, "uBack");

            Ok(ControlProgram {
                prog,
                vao,
                vbo,
                ubo,
                offsets,
                block: vec![0.0; float_len],
                u_back,
            })
        }
    }

    unsafe fn make_rgba_tex(
        gl: &glow::Context,
        w: u32,
        h: u32,
        rgba: &[u8],
        mipmapped: bool,
    ) -> Result<glow::Texture, String> {
        unsafe {
            gl.active_texture(glow::TEXTURE0);
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            let tex = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                if mipmapped { glow::LINEAR_MIPMAP_LINEAR } else { glow::LINEAR } as i32,
            );
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w as i32,
                h as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(rgba)),
            );
            if mipmapped {
                gl.generate_mipmap(glow::TEXTURE_2D);
            }
            Ok(tex)
        }
    }

    /// Reclaim textures queued from the previous rendered frame.
    pub fn sweep_graveyard(&mut self) {
        unsafe {
            for tex in self.prev_graveyard.drain(..) {
                self.gl.delete_texture(tex);
            }
        }
        std::mem::swap(&mut self.prev_graveyard, &mut self.graveyard);
    }

    /// Free every lens target (low-effects): Slint must already have dropped
    /// its references. Only borrowed outputs need deferred deletion.
    pub fn release_targets(&mut self) {
        let _guard = unsafe { GlStateGuard::capture(&self.gl) };
        unsafe {
            for (_, t) in self.targets.drain() {
                self.graveyard.push(t.tex[0]);
                self.graveyard.push(t.tex[1]);
                if let Some((tex, _)) = t.back {
                    self.gl.delete_texture(tex);
                }
                self.gl.delete_framebuffer(t.fbo);
            }
        }
    }

    /// Only changed static content needs an upload. The slider is fully procedural.
    pub fn render_control(&mut self, slot: &'static str, p: &ControlDrawParams) -> Option<Image> {
        let _guard = unsafe { GlStateGuard::capture(&self.gl) };
        let w = p.width.max(2);
        let h = p.height.max(2);
        unsafe {
            self.gl.active_texture(glow::TEXTURE0);
            let target = match self.targets.get_mut(slot) {
                Some(t) => {
                    t.resize_if_needed(&self.gl, w, h, &mut self.graveyard).ok()?;
                    t
                }
                None => {
                    let t = PingPongTarget::new(&self.gl, w, h).ok()?;
                    self.targets.insert(slot, t);
                    self.targets.get_mut(slot)?
                }
            };
            let out_tex = target.next_draw_texture();

            let cached = target.back.map(|(_, key)| key);
            if let Some(key) = p.backdrop.filter(|key| Some(*key) != cached) {
                key.rasterize(&mut self.scratch, w, h);
                let tex = if let Some((tex, _)) = target.back {
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                    self.gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
                    self.gl.tex_sub_image_2d(
                        glow::TEXTURE_2D, 0, 0, 0, w as i32, h as i32,
                        glow::RGBA, glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&self.scratch)),
                    );
                    self.gl.generate_mipmap(glow::TEXTURE_2D);
                    tex
                } else {
                    Self::make_rgba_tex(&self.gl, w, h, &self.scratch, true).ok()?
                };
                target.back = Some((tex, key));
            }
            let back = target.back.map_or(self.empty_tex, |(tex, _)| tex);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(back));

            // Pack Lens std140 UBO block
            self.ctrl.block.fill(0.0);
            let set1 = |b: &mut [f32], o: &HashMap<String, usize>, k: &str, v: f32| {
                if let Some(&i) = o.get(k) {
                    if i < b.len() {
                        b[i] = v;
                    }
                }
            };
            let set2 = |b: &mut [f32], o: &HashMap<String, usize>, k: &str, v: [f32; 2]| {
                if let Some(&i) = o.get(k) {
                    if i + 1 < b.len() {
                        b[i] = v[0];
                        b[i + 1] = v[1];
                    }
                }
            };
            let set3 = |b: &mut [f32], o: &HashMap<String, usize>, k: &str, v: [f32; 3]| {
                if let Some(&i) = o.get(k) {
                    if i + 2 < b.len() {
                        b[i] = v[0];
                        b[i + 1] = v[1];
                        b[i + 2] = v[2];
                    }
                }
            };
            let set4 = |b: &mut [f32], o: &HashMap<String, usize>, k: &str, v: [f32; 4]| {
                if let Some(&i) = o.get(k) {
                    if i + 3 < b.len() {
                        b[i] = v[0];
                        b[i + 1] = v[1];
                        b[i + 2] = v[2];
                        b[i + 3] = v[3];
                    }
                }
            };

            let unit_dev = (p.unit * p.dpr).max(0.01);
            let device_px = 1.0 / unit_dev;
            let blur_shift = (unit_dev / SHADER_DPR_REF).max(1e-3).log2();
            let o = &self.ctrl.offsets;
            let b = &mut self.ctrl.block;
            set2(b, o, "uSize", [w as f32, h as f32]);
            set1(b, o, "uUnit", unit_dev);
            set2(b, o, "uCenter", p.center);
            set2(b, o, "uStretch", p.stretch);
            set2(b, o, "uHalf", [p.half[0].max(0.5), p.half[1].max(0.5)]);
            set1(b, o, "uRadius", p.radius.clamp(0.0, p.half[0].min(p.half[1]) - 0.5));
            set1(b, o, "uBevel", p.bevel.max(1.0));
            set1(b, o, "uRefract", p.refract);
            set2(b, o, "uShift", p.shift);
            set1(b, o, "uMag", p.mag);
            set1(b, o, "uDisp", p.disp);
            set1(b, o, "uBlurC", p.blur_c);
            set1(b, o, "uBlurE", p.blur_e);
            set1(b, o, "uBlurShift", blur_shift);
            set3(b, o, "uSurface", p.surface);
            set1(b, o, "uTopRefl", p.top_refl);
            set3(b, o, "uFrostCenter", p.frost_center);
            set3(b, o, "uFrostEdge", p.frost_edge);
            set1(b, o, "uFrost", p.frost);
            set1(b, o, "uInner", p.inner);
            set2(b, o, "uLightDir", p.light_dir);
            set1(b, o, "uLightMix", p.light_mix);
            set1(b, o, "uDevicePx", device_px);
            set1(b, o, "uRim", p.rim);
            set1(b, o, "uCaustic", p.caustic);
            set4(b, o, "uLight", p.pointer_light);
            set1(b, o, "uLensOn", p.lens_on);
            set1(b, o, "u_fill", saturate(p.fill));
            set4(b, o, "u_fill_color", p.fill_color);
            set4(b, o, "u_track_color", p.track_color);
            set3(b, o, "u_track", p.track);
            set1(b, o, "uShSoft", p.sh_soft);
            set1(b, o, "uShOff", p.sh_off);
            set1(b, o, "uShOp", p.sh_op);

            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
            self.gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(out_tex),
                0,
            );
            self.gl.viewport(0, 0, w as i32, h as i32);
            self.gl.disable(glow::BLEND);
            self.gl.disable(glow::DEPTH_TEST);
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.disable(glow::STENCIL_TEST);
            self.gl.disable(glow::CULL_FACE);
            self.gl.color_mask(true, true, true, true);

            self.gl.use_program(Some(self.ctrl.prog));
            self.gl.uniform_1_i32(self.ctrl.u_back.as_ref(), 0);
            self.gl.bind_buffer_base(glow::UNIFORM_BUFFER, 0, Some(self.ctrl.ubo));
            let ubo_bytes = std::slice::from_raw_parts(
                self.ctrl.block.as_ptr() as *const u8,
                self.ctrl.block.len() * 4,
            );
            self.gl.buffer_sub_data_u8_slice(glow::UNIFORM_BUFFER, 0, ubo_bytes);

            self.gl.bind_vertex_array(Some(self.ctrl.vao));
            self.gl.draw_arrays(glow::TRIANGLES, 0, 6);

            Some(target.to_slint_image(out_tex))
        }
    }

    pub fn teardown(mut self) {
        self.sweep_graveyard();
        self.sweep_graveyard();
        let _guard = unsafe { GlStateGuard::capture(&self.gl) };
        unsafe {
            for (_, t) in self.targets.drain() {
                t.destroy(&self.gl);
            }
            self.gl.delete_texture(self.empty_tex);
            self.gl.delete_program(self.ctrl.prog);
            self.gl.delete_vertex_array(self.ctrl.vao);
            self.gl.delete_buffer(self.ctrl.vbo);
            self.gl.delete_buffer(self.ctrl.ubo);
        }
    }
}

/// Static switch track. The shader blends the active colour using the cached alpha.
fn rasterize_switch_bottom_up(
    buf: &mut Vec<u8>,
    w: u32,
    h: u32,
    [track_x, track_cy, track_len, track_h]: [f32; 4],
    track_rgba: [f32; 4],
) {
    let needed = (w * h * 4) as usize;
    buf.clear();
    buf.resize(needed, 0);

    let r = track_h * 0.5;
    let hx = (track_len * 0.5).max(r);
    let hy = r.max(1.0);
    let tcx = track_x + hx;

    for y in 0..h {
        // Output row `y` is OpenGL bottom-up; logical top-down coordinate is `py`.
        let py = (h as f32 - 1.0 - y as f32) + 0.5;
        let dy = py - track_cy;
        if dy.abs() > hy + 2.0 {
            continue;
        }
        let row_off = (y * w * 4) as usize;
        for x in 0..w {
            let px = x as f32 + 0.5;
            let d_track = sd_box(px - tcx, dy, (hx - r).max(0.0), (hy - r).max(0.0)) - r;
            let a_track = 1.0 - smoothstep(-0.75, 0.75, d_track);
            if a_track <= 0.0 {
                continue;
            }
            let a_c = track_rgba[3] * a_track;
            let [r_c, g_c, b_c] = [track_rgba[0] * a_c, track_rgba[1] * a_c, track_rgba[2] * a_c];
            let i = row_off + (x * 4) as usize;
            buf[i] = (saturate(r_c) * 255.0 + 0.5) as u8;
            buf[i + 1] = (saturate(g_c) * 255.0 + 0.5) as u8;
            buf[i + 2] = (saturate(b_c) * 255.0 + 0.5) as u8;
            buf[i + 3] = (saturate(a_c) * 255.0 + 0.5) as u8;
        }
    }
}

/// Rasterize subtle segmented tab pill well & markers beneath the sliding glass lens
/// so the lens visibly bends & magnifies the tab bar divider geometry as it glides.
fn rasterize_tabs_well_bottom_up(
    buf: &mut Vec<u8>,
    w: u32,
    h: u32,
    pad: f32,
    count: usize,
    well_rgba: [f32; 4],
    tick_rgba: [f32; 4],
) {
    let needed = (w * h * 4) as usize;
    buf.clear();
    buf.resize(needed, 0);
    let inner_w = (w as f32 - 2.0 * pad).max(4.0);
    let inner_h = (h as f32 - 2.0 * pad).max(4.0);
    let r = inner_h * 0.5;
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let hx = inner_w * 0.5;
    let hy = inner_h * 0.5;
    let step = if count > 1 { inner_w / count as f32 } else { inner_w };

    for y in 0..h {
        let py = (h as f32 - 1.0 - y as f32) + 0.5;
        let dy = py - cy;
        let row_off = (y * w * 4) as usize;
        for x in 0..w {
            let px = x as f32 + 0.5;
            let d = sd_box(px - cx, dy, (hx - r).max(0.0), (hy - r).max(0.0)) - r;
            let a = 1.0 - smoothstep(-0.75, 0.75, d);
            if a <= 0.0 {
                continue;
            }
            let mut rc = well_rgba[0] * well_rgba[3] * a;
            let mut gc = well_rgba[1] * well_rgba[3] * a;
            let mut bc = well_rgba[2] * well_rgba[3] * a;
            let mut ac = well_rgba[3] * a;

            if count > 1 && dy.abs() < inner_h * 0.24 {
                let rel_x = px - pad;
                for k in 1..count {
                    let div_x = k as f32 * step;
                    if (rel_x - div_x).abs() < 1.0 {
                        let ta = tick_rgba[3] * (1.0 - (rel_x - div_x).abs());
                        let inv = 1.0 - ta;
                        rc = tick_rgba[0] * ta + rc * inv;
                        gc = tick_rgba[1] * ta + gc * inv;
                        bc = tick_rgba[2] * ta + bc * inv;
                        ac = ta + ac * inv;
                    }
                }
            }
            let i = row_off + (x * 4) as usize;
            buf[i] = (saturate(rc) * 255.0 + 0.5) as u8;
            buf[i + 1] = (saturate(gc) * 255.0 + 0.5) as u8;
            buf[i + 2] = (saturate(bc) * 255.0 + 0.5) as u8;
            buf[i + 3] = (saturate(ac) * 255.0 + 0.5) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_backdrops_track_content_and_preserve_transparent_margins() {
        let mut pixels = Vec::new();
        let switch = |color| Backdrop::Switch { rect: [8.0, 12.0, 48.0, 6.0], color };
        let dark = switch([0.22, 0.23, 0.26, 1.0]);
        dark.rasterize(&mut pixels, 64, 24);
        assert_eq!(pixels.len(), 64 * 24 * 4);
        assert_eq!(pixels[3], 0);
        assert_eq!(pixels[(12 * 64 + 32) * 4 + 3], 255);
        assert_ne!(dark, switch([0.78, 0.78, 0.80, 1.0]));

        let tabs = |count| Backdrop::Tabs {
            pad: 4.0,
            count,
            well: [1.0, 1.0, 1.0, 0.08],
            tick: [1.0, 1.0, 1.0, 0.18],
        };
        assert_ne!(tabs(2), tabs(3));
        tabs(2).rasterize(&mut pixels, 64, 24);
        let divider = (12 * 64 + 32) * 4 + 3;
        let before = pixels[divider];
        tabs(3).rasterize(&mut pixels, 64, 24);
        assert!(pixels[divider] < before);
    }
}
