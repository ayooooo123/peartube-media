//! Dolby Vision Profile 5 on a phone or TV without a Dolby Vision decoder.
//!
//! The plain HEVC decoder writes into an [`ImageReader`]. A shader reads each picture's own codes
//! (`GL_EXT_YUV_target` skips the driver's YUV to RGB step), converts them with that picture's
//! [`P5Params`], and posts BT.2020 PQ to the video window at the time the codec would have.
//!
//! One thread, the video owner, opens, draws and drops this. The codec must be gone before the drop,
//! and the window must outlive it.

use super::audio::system_property;
use crate::android_video::switches::gl_pq_shown_right;
use crate::headers::dovi_p5::{P5Images, P5Params, P5Screen};
use ndk::data_space::DataSpace;
use ndk::hardware_buffer::HardwareBufferUsage;
use ndk::hardware_buffer_format::HardwareBufferFormat;
use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
use ndk::native_window::NativeWindow;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Arc;

/// One on screen in GL, one ready, one being written.
const MAX_IMAGES: i32 = 3;

const VERTEX: &str = "#version 300 es
uniform vec2 u_crop;
out highp vec2 v_uv;
void main() {
    vec2 p = vec2(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0);
    v_uv = vec2(p.x + 1.0, 1.0 - p.y) * 0.5 * u_crop;
    gl_Position = vec4(p, 0.0, 1.0);
}
";

const FRAGMENT: &str = concat!(
    "#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
#extension GL_EXT_YUV_target : require
precision highp float;
precision highp int;
uniform highp __samplerExternal2DY2YEXT u_picture;
in highp vec2 v_uv;
vec3 codes() { return texture(u_picture, v_uv).xyz; }
",
    include_str!("../headers/dovi_p5.frag")
);

type Ptr = *mut c_void;

#[link(name = "EGL")]
unsafe extern "C" {
    fn eglGetDisplay(native: Ptr) -> Ptr;
    fn eglInitialize(dpy: Ptr, major: *mut i32, minor: *mut i32) -> u32;
    fn eglQueryString(dpy: Ptr, name: i32) -> *const c_char;
    fn eglChooseConfig(dpy: Ptr, attribs: *const i32, out: *mut Ptr, size: i32, n: *mut i32) -> u32;
    fn eglGetConfigAttrib(dpy: Ptr, config: Ptr, attrib: i32, value: *mut i32) -> u32;
    fn eglCreateContext(dpy: Ptr, config: Ptr, share: Ptr, attribs: *const i32) -> Ptr;
    fn eglDestroyContext(dpy: Ptr, ctx: Ptr) -> u32;
    fn eglCreateWindowSurface(dpy: Ptr, config: Ptr, window: Ptr, attribs: *const i32) -> Ptr;
    fn eglDestroySurface(dpy: Ptr, surface: Ptr) -> u32;
    fn eglQuerySurface(dpy: Ptr, surface: Ptr, attrib: i32, value: *mut i32) -> u32;
    fn eglMakeCurrent(dpy: Ptr, draw: Ptr, read: Ptr, ctx: Ptr) -> u32;
    fn eglSwapBuffers(dpy: Ptr, surface: Ptr) -> u32;
    fn eglGetProcAddress(name: *const c_char) -> Ptr;
    fn eglGetError() -> i32;
}

#[link(name = "GLESv3")]
unsafe extern "C" {
    fn glGetString(name: u32) -> *const c_char;
    fn glCreateShader(kind: u32) -> u32;
    fn glShaderSource(shader: u32, n: i32, text: *const *const c_char, len: *const i32);
    fn glCompileShader(shader: u32);
    fn glGetShaderiv(shader: u32, name: u32, out: *mut i32);
    fn glGetShaderInfoLog(shader: u32, size: i32, len: *mut i32, out: *mut c_char);
    fn glDeleteShader(shader: u32);
    fn glCreateProgram() -> u32;
    fn glAttachShader(program: u32, shader: u32);
    fn glLinkProgram(program: u32);
    fn glGetProgramiv(program: u32, name: u32, out: *mut i32);
    fn glGetProgramInfoLog(program: u32, size: i32, len: *mut i32, out: *mut c_char);
    fn glUseProgram(program: u32);
    fn glGetUniformLocation(program: u32, name: *const c_char) -> i32;
    fn glUniform1f(at: i32, x: f32);
    fn glUniform2f(at: i32, x: f32, y: f32);
    fn glUniform3fv(at: i32, n: i32, v: *const f32);
    fn glUniform4fv(at: i32, n: i32, v: *const f32);
    fn glUniformMatrix3fv(at: i32, n: i32, transpose: u8, v: *const f32);
    fn glGenTextures(n: i32, out: *mut u32);
    fn glBindTexture(target: u32, texture: u32);
    fn glTexParameteri(target: u32, name: u32, value: i32);
    fn glViewport(x: i32, y: i32, w: i32, h: i32);
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glClear(mask: u32);
    fn glDrawArrays(mode: u32, first: i32, n: i32);
    fn glFinish();
    fn glGetError() -> u32;
}

const EGL_NONE: i32 = 0x3038;
const EGL_RED_SIZE: i32 = 0x3024;
const TEXTURE_EXTERNAL: u32 = 0x8D65;

type GetClientBuffer = unsafe extern "C" fn(*const c_void) -> Ptr;
type CreateImage = unsafe extern "C" fn(Ptr, Ptr, u32, Ptr, *const i32) -> Ptr;
type DestroyImage = unsafe extern "C" fn(Ptr, Ptr) -> u32;
type ImageTarget = unsafe extern "C" fn(u32, Ptr);
type PresentationTime = unsafe extern "C" fn(Ptr, Ptr, i64) -> u32;

struct Extensions {
    client_buffer: GetClientBuffer,
    create_image: CreateImage,
    destroy_image: DestroyImage,
    image_target: ImageTarget,
    presentation_time: PresentationTime,
}

struct Uniforms {
    crop: i32,
    inner: i32,
    piece: i32,
    mmr: i32,
    range: i32,
    scale: i32,
    offset: i32,
    ipt_to_lms: i32,
    lms_to_rgb: i32,
}

pub struct P5Gpu {
    display: Ptr,
    config: Ptr,
    context: Ptr,
    surface: Ptr,
    ext: Extensions,
    at: Uniforms,
    size: (i32, i32),
    reader: ImageReader,
    images: P5Images,
}

impl P5Gpu {
    /// The error names what this device lacks.
    pub fn open(window: &NativeWindow, width: u32, height: u32) -> Result<Self, String> {
        let sdk = system_property(c"ro.build.version.sdk");
        if !gl_pq_shown_right(&sdk) {
            return Err(format!("no right PQ output on API {:?}", String::from_utf8_lossy(&sdk)));
        }
        let size = (width as i32, height as i32);
        if size.0 <= 0 || size.1 <= 0 {
            return Err("no picture size".into());
        }
        let reader = ImageReader::new_with_usage(
            size.0,
            size.1,
            ImageFormat::PRIVATE,
            HardwareBufferUsage::GPU_SAMPLED_IMAGE,
            MAX_IMAGES,
        )
        .map_err(|e| format!("image reader: {e:?}"))?;

        // SAFETY: plain EGL calls with valid, terminated attribute lists. The display is the process's
        // own and stays initialized: the app's UI draws on it too.
        let (display, config, context, ext) = unsafe {
            let display = eglGetDisplay(std::ptr::null_mut());
            if eglInitialize(display, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
                return Err(egl_error("eglInitialize"));
            }
            let names = text(eglQueryString(display, 0x3055));
            for need in [
                "EGL_EXT_gl_colorspace_bt2020_pq",
                "EGL_ANDROID_get_native_client_buffer",
                "EGL_ANDROID_presentation_time",
                "EGL_KHR_image_base",
            ] {
                if !names.split(' ').any(|n| n == need) {
                    return Err(format!("no {need}"));
                }
            }
            let ext = Extensions {
                client_buffer: std::mem::transmute::<Ptr, GetClientBuffer>(proc(
                    c"eglGetNativeClientBufferANDROID",
                )?),
                create_image: std::mem::transmute::<Ptr, CreateImage>(proc(c"eglCreateImageKHR")?),
                destroy_image: std::mem::transmute::<Ptr, DestroyImage>(proc(
                    c"eglDestroyImageKHR",
                )?),
                image_target: std::mem::transmute::<Ptr, ImageTarget>(proc(
                    c"glEGLImageTargetTexture2DOES",
                )?),
                presentation_time: std::mem::transmute::<Ptr, PresentationTime>(proc(
                    c"eglPresentationTimeANDROID",
                )?),
            };
            let config = ten_bit_config(display)?;
            let version = [0x3098, 3, EGL_NONE];
            let context =
                eglCreateContext(display, config, std::ptr::null_mut(), version.as_ptr());
            if context.is_null() {
                return Err(egl_error("eglCreateContext"));
            }
            (display, config, context, ext)
        };
        // From here a drop releases the context.
        let mut gpu = Self {
            display,
            config,
            context,
            surface: std::ptr::null_mut(),
            ext,
            at: Uniforms {
                crop: -1,
                inner: -1,
                piece: -1,
                mmr: -1,
                range: -1,
                scale: -1,
                offset: -1,
                ipt_to_lms: -1,
                lms_to_rgb: -1,
            },
            size,
            reader,
            images: P5Images::default(),
        };
        gpu.set_window(window)?;
        // SAFETY: set_window made the context current on this thread.
        gpu.at = unsafe { build_program()? };
        Ok(gpu)
    }

    /// The window the codec writes to.
    pub fn codec_window(&self) -> Result<NativeWindow, String> {
        self.reader
            .window()
            .map_err(|e| format!("image reader window: {e:?}"))
    }

    /// Moves the output to `window`. The codec and its pictures stay.
    pub fn set_window(&mut self, window: &NativeWindow) -> Result<(), String> {
        self.detach();
        // The window scales a picture-sized buffer to the view, as it does for a codec.
        window
            .set_buffers_geometry(self.size.0, self.size.1, None)
            .map_err(|e| format!("window size: {e:?}"))?;
        let bt2020_pq = [0x309D, 0x3340, EGL_NONE];
        // SAFETY: the caller keeps `window` alive until detach.
        unsafe {
            self.surface = eglCreateWindowSurface(
                self.display,
                self.config,
                window.ptr().as_ptr().cast(),
                bt2020_pq.as_ptr(),
            );
            if self.surface.is_null() {
                return Err(egl_error("eglCreateWindowSurface"));
            }
            if eglMakeCurrent(self.display, self.surface, self.surface, self.context) == 0 {
                let error = egl_error("eglMakeCurrent");
                // The caller gives the window back after an error: nothing may stay connected to it.
                self.detach();
                return Err(error);
            }
        }
        Ok(())
    }

    fn detach(&mut self) {
        let none = std::ptr::null_mut();
        // SAFETY: display and surface are ours; no context stays current on a destroyed surface.
        unsafe {
            eglMakeCurrent(self.display, none, none, none);
            if !self.surface.is_null() {
                eglDestroySurface(self.display, self.surface);
                self.surface = none;
            }
        }
    }

    /// The codec is about to release a picture for `present_ns`. Gives the time to release it with.
    pub fn expect(&mut self, present_ns: i64, params: Arc<P5Params>) -> i64 {
        self.images.expect(present_ns, params)
    }

    pub fn waiting(&self) -> bool {
        self.images.waiting()
    }

    /// After a codec flush: its released pictures may never come, and must not be drawn if they do.
    pub fn forget(&mut self) {
        self.images.forget();
    }

    /// Shows every picture that has come, while the request is `current`.
    pub fn draw_ready(&mut self, current: &dyn Fn() -> bool) -> Result<(), String> {
        let mut images = std::mem::take(&mut self.images);
        let result = images.show(current, self);
        self.images = images;
        result
    }

    /// Shows the last pictures of the stream, before its end is reported, while the request is `current`.
    pub fn finish(&mut self, current: &dyn Fn() -> bool) -> Result<(), String> {
        let mut images = std::mem::take(&mut self.images);
        let result = images.finish(current, self);
        self.images = images;
        result
    }
}

impl P5Screen for P5Gpu {
    type Image = Image;

    fn next_image(&mut self) -> Result<Option<(i64, Image)>, String> {
        match self.reader.acquire_next_image() {
            Ok(AcquireResult::Image(image)) => {
                let time = image
                    .timestamp()
                    .map_err(|e| format!("image time: {e:?}"))?;
                Ok(Some((time, image)))
            }
            Ok(_) => Ok(None),
            Err(e) => Err(format!("acquire image: {e:?}")),
        }
    }

    fn draw(&mut self, image: &Image, params: &P5Params) -> Result<(), String> {
        let buffer = image
            .hardware_buffer()
            .map_err(|e| format!("image buffer: {e:?}"))?;
        let crop = image
            .crop_rect()
            .map_err(|e| format!("image crop: {e:?}"))?;
        let desc = buffer.describe();
        let part = |used: i32, whole: u32| {
            if used > 0 && whole > 0 {
                (used as f32 / whole as f32).min(1.0)
            } else {
                1.0
            }
        };
        let u = params.uniforms();
        let preserved = [0x30D2, 1, EGL_NONE];
        // SAFETY: the context is current on this thread, `image` outlives the draw (glFinish), and each
        // array has the length its uniform declares.
        unsafe {
            let picture = (self.ext.create_image)(
                self.display,
                std::ptr::null_mut(),
                0x3140,
                (self.ext.client_buffer)(buffer.as_ptr().cast()),
                preserved.as_ptr(),
            );
            if picture.is_null() {
                return Err(egl_error("eglCreateImage"));
            }
            (self.ext.image_target)(TEXTURE_EXTERNAL, picture);
            let (mut w, mut h) = self.size;
            eglQuerySurface(self.display, self.surface, 0x3057, &mut w);
            eglQuerySurface(self.display, self.surface, 0x3056, &mut h);
            glViewport(0, 0, w, h);
            glUniform2f(
                self.at.crop,
                part(crop.right, desc.width),
                part(crop.bottom, desc.height),
            );
            glUniform4fv(self.at.inner, 6, u.inner.as_ptr());
            glUniform4fv(self.at.piece, 24, u.piece.as_ptr());
            glUniform4fv(self.at.mmr, 144, u.mmr.as_ptr());
            glUniform4fv(self.at.range, 3, u.range.as_ptr());
            glUniform1f(self.at.scale, u.scale);
            glUniform3fv(self.at.offset, 1, params.offset.as_ptr());
            glUniformMatrix3fv(self.at.ipt_to_lms, 1, 1, params.ipt_to_lms.as_ptr());
            glUniformMatrix3fv(self.at.lms_to_rgb, 1, 1, params.lms_to_rgb.as_ptr());
            glDrawArrays(4, 0, 3);
            let error = glGetError();
            // shortcut: the CPU waits for the GPU, so the codec cannot write into a picture still being
            // read. A release fence (Image::delete_async) removes the wait if 4K needs the time.
            glFinish();
            (self.ext.destroy_image)(self.display, picture);
            if error != 0 {
                return Err(format!("draw: GL error {error:#x}"));
            }
        }
        Ok(())
    }

    fn swap(&mut self, present_ns: i64) -> Result<(), String> {
        // SAFETY: the context and its window surface are current on this thread.
        unsafe {
            (self.ext.presentation_time)(self.display, self.surface, present_ns);
            if eglSwapBuffers(self.display, self.surface) == 0 {
                return Err(egl_error("eglSwapBuffers"));
            }
        }
        Ok(())
    }
}

impl Drop for P5Gpu {
    fn drop(&mut self) {
        self.detach();
        // SAFETY: the context is ours and no longer current. It owns the program and the texture.
        unsafe { eglDestroyContext(self.display, self.context) };
    }
}

/// Covers the last picture on a window that no decoder uses any more, and disconnects from it. A CPU lock would
/// stay connected for the life of the Surface, and Android then refuses the next codec on it.
pub fn post_black(window: &NativeWindow) -> Result<(), String> {
    let none = std::ptr::null_mut();
    // The compositor scales the small buffer to the view.
    window
        .set_buffers_geometry(16, 16, Some(HardwareBufferFormat::R8G8B8A8_UNORM))
        .map_err(|e| format!("window size: {e:?}"))?;
    window.set_buffers_data_space(DataSpace::Srgb).map_err(|e| format!("window colours: {e:?}"))?;
    // SAFETY: plain EGL calls with terminated attribute lists. The caller holds `window`. The display stays
    // initialized: the app's UI draws on it too. The surface and the context are ours and end here.
    unsafe {
        let display = eglGetDisplay(none);
        if eglInitialize(display, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
            return Err(egl_error("eglInitialize"));
        }
        let want = [
            0x3033, 4, // window
            0x3040, 4, // OpenGL ES 2
            EGL_RED_SIZE, 8, 0x3023, 8, 0x3022, 8, EGL_NONE,
        ];
        let (mut config, mut n) = (none, 0);
        if eglChooseConfig(display, want.as_ptr(), &mut config, 1, &mut n) == 0 || n < 1 {
            return Err(egl_error("eglChooseConfig"));
        }
        let version = [0x3098, 2, EGL_NONE];
        let context = eglCreateContext(display, config, none, version.as_ptr());
        if context.is_null() {
            return Err(egl_error("eglCreateContext"));
        }
        let surface = eglCreateWindowSurface(display, config, window.ptr().as_ptr().cast(), [EGL_NONE].as_ptr());
        let result = if surface.is_null() {
            Err(egl_error("eglCreateWindowSurface"))
        } else if eglMakeCurrent(display, surface, surface, context) == 0 {
            Err(egl_error("eglMakeCurrent"))
        } else {
            glClearColor(0.0, 0.0, 0.0, 1.0);
            glClear(0x4000);
            if eglSwapBuffers(display, surface) == 0 { Err(egl_error("eglSwapBuffers")) } else { Ok(()) }
        };
        // A surface that is still current would keep its connection.
        eglMakeCurrent(display, none, none, none);
        if !surface.is_null() {
            eglDestroySurface(display, surface);
        }
        eglDestroyContext(display, context);
        result
    }
}

/// `eglChooseConfig` lists deeper formats first, so 10 bits must be asked for by exact value.
unsafe fn ten_bit_config(display: Ptr) -> Result<Ptr, String> {
    let want = [
        0x3033, 4, // window
        0x3040, 0x40, // OpenGL ES 3
        EGL_RED_SIZE, 10, 0x3023, 10, 0x3022, 10, 0x3021, 2, EGL_NONE,
    ];
    let mut configs = [std::ptr::null_mut(); 64];
    let mut n = 0;
    // SAFETY: `configs` holds the 64 entries the call may write.
    let ok = unsafe { eglChooseConfig(display, want.as_ptr(), configs.as_mut_ptr(), 64, &mut n) };
    if ok == 0 {
        return Err(egl_error("eglChooseConfig"));
    }
    configs[..n.clamp(0, 64) as usize]
        .iter()
        .copied()
        .find(|&config| {
            let mut red = 0;
            // SAFETY: `config` came from this display.
            unsafe { eglGetConfigAttrib(display, config, EGL_RED_SIZE, &mut red) != 0 && red == 10 }
        })
        .ok_or_else(|| "no 10-bit window format".into())
}

/// Needs a current context. Leaves the program and the picture texture bound.
unsafe fn build_program() -> Result<Uniforms, String> {
    // SAFETY: the caller made a context current; every name is a terminated string.
    unsafe {
        let names = text(glGetString(0x1F03));
        for need in ["GL_EXT_YUV_target", "GL_OES_EGL_image_external_essl3"] {
            if !names.split(' ').any(|n| n == need) {
                return Err(format!("no {need}"));
            }
        }
        let program = glCreateProgram();
        for (kind, source) in [(0x8B31, VERTEX), (0x8B30, FRAGMENT)] {
            let shader = glCreateShader(kind);
            let source_ptr = source.as_ptr().cast();
            glShaderSource(shader, 1, &source_ptr, &(source.len() as i32));
            glCompileShader(shader);
            let mut ok = 0;
            glGetShaderiv(shader, 0x8B81, &mut ok);
            if ok == 0 {
                let mut log = [0u8; 1024];
                glGetShaderInfoLog(shader, 1023, std::ptr::null_mut(), log.as_mut_ptr().cast());
                return Err(format!("shader: {}", text(log.as_ptr().cast())));
            }
            glAttachShader(program, shader);
            glDeleteShader(shader);
        }
        glLinkProgram(program);
        let mut ok = 0;
        glGetProgramiv(program, 0x8B82, &mut ok);
        if ok == 0 {
            let mut log = [0u8; 1024];
            glGetProgramInfoLog(program, 1023, std::ptr::null_mut(), log.as_mut_ptr().cast());
            return Err(format!("program: {}", text(log.as_ptr().cast())));
        }
        glUseProgram(program);
        let mut texture = 0;
        glGenTextures(1, &mut texture);
        glBindTexture(TEXTURE_EXTERNAL, texture);
        // Linear, and clamped at the edge.
        for (name, value) in [(0x2801, 0x2601), (0x2800, 0x2601), (0x2802, 0x812F), (0x2803, 0x812F)] {
            glTexParameteri(TEXTURE_EXTERNAL, name, value);
        }
        let at = |name: &str| {
            let name = CString::new(name).expect("uniform name without NUL");
            glGetUniformLocation(program, name.as_ptr())
        };
        Ok(Uniforms {
            crop: at("u_crop"),
            inner: at("u_inner"),
            piece: at("u_piece"),
            mmr: at("u_mmr"),
            range: at("u_range"),
            scale: at("u_scale"),
            offset: at("u_offset"),
            ipt_to_lms: at("u_ipt_to_lms"),
            lms_to_rgb: at("u_lms_to_rgb"),
        })
    }
}

fn proc(name: &CStr) -> Result<Ptr, String> {
    // SAFETY: `name` is terminated.
    let found = unsafe { eglGetProcAddress(name.as_ptr()) };
    if found.is_null() {
        return Err(format!("no {}", name.to_string_lossy()));
    }
    Ok(found)
}

/// SAFETY: `s` is null or a terminated string.
unsafe fn text(s: *const c_char) -> String {
    if s.is_null() {
        return String::new();
    }
    // SAFETY: as above.
    unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
}

fn egl_error(call: &str) -> String {
    // SAFETY: reads this thread's last EGL error.
    format!("{call}: EGL error {:#x}", unsafe { eglGetError() })
}
