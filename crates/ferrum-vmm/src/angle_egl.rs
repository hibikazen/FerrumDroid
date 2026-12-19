use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExA, LOAD_WITH_ALTERED_SEARCH_PATH,
};

type EglDisplay = *mut c_void;
type EglConfig = *mut c_void;
type EglSurface = *mut c_void;
type EglContext = *mut c_void;
type EglBoolean = u32;
type EglInt = i32;

const EGL_DEFAULT_DISPLAY: *mut c_void = std::ptr::null_mut();
const EGL_VENDOR: EglInt = 0x3053;
const EGL_VERSION: EglInt = 0x3054;
const EGL_RED_SIZE: EglInt = 0x3024;
const EGL_GREEN_SIZE: EglInt = 0x3023;
const EGL_BLUE_SIZE: EglInt = 0x3022;
const EGL_ALPHA_SIZE: EglInt = 0x3021;
const EGL_SURFACE_TYPE: EglInt = 0x3033;
const EGL_PBUFFER_BIT: EglInt = 0x0001;
const EGL_RENDERABLE_TYPE: EglInt = 0x3040;
const EGL_OPENGL_ES2_BIT: EglInt = 0x0004;
const EGL_WIDTH: EglInt = 0x3057;
const EGL_HEIGHT: EglInt = 0x3056;
const EGL_CONTEXT_CLIENT_VERSION: EglInt = 0x3098;
const EGL_NONE: EglInt = 0x3038;

const GL_COLOR_BUFFER_BIT: u32 = 0x0000_4000;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;

type FnEglGetDisplay = unsafe extern "system" fn(*mut c_void) -> EglDisplay;
type FnEglInitialize = unsafe extern "system" fn(EglDisplay, *mut EglInt, *mut EglInt) -> EglBoolean;
type FnEglTerminate = unsafe extern "system" fn(EglDisplay) -> EglBoolean;
type FnEglQueryString = unsafe extern "system" fn(EglDisplay, EglInt) -> *const c_char;
type FnEglChooseConfig =
    unsafe extern "system" fn(EglDisplay, *const EglInt, *mut EglConfig, EglInt, *mut EglInt) -> EglBoolean;
type FnEglCreatePbufferSurface =
    unsafe extern "system" fn(EglDisplay, EglConfig, *const EglInt) -> EglSurface;
type FnEglDestroySurface = unsafe extern "system" fn(EglDisplay, EglSurface) -> EglBoolean;
type FnEglCreateContext =
    unsafe extern "system" fn(EglDisplay, EglConfig, EglContext, *const EglInt) -> EglContext;
type FnEglDestroyContext = unsafe extern "system" fn(EglDisplay, EglContext) -> EglBoolean;
type FnEglMakeCurrent =
    unsafe extern "system" fn(EglDisplay, EglSurface, EglSurface, EglContext) -> EglBoolean;

type FnGlClearColor = unsafe extern "system" fn(f32, f32, f32, f32);
type FnGlClear = unsafe extern "system" fn(u32);
type FnGlReadPixels = unsafe extern "system" fn(i32, i32, i32, i32, u32, u32, *mut c_void);

/// Dynamically loaded Google ANGLE (`libEGL.dll` + `libGLESv2.dll`) 3D offscreen renderer.
pub struct AngleEgl {
    egl_module: *mut c_void,
    gles_module: *mut c_void,
    display: EglDisplay,
    surface: EglSurface,
    context: EglContext,
    egl_terminate: FnEglTerminate,
    egl_destroy_surface: FnEglDestroySurface,
    egl_destroy_context: FnEglDestroyContext,
    egl_make_current: FnEglMakeCurrent,
    egl_query_string: FnEglQueryString,
    gl_clear_color: FnGlClearColor,
    gl_clear: FnGlClear,
    gl_read_pixels: FnGlReadPixels,
    pub major: i32,
    pub minor: i32,
    pub width: i32,
    pub height: i32,
}

unsafe impl Send for AngleEgl {}

impl AngleEgl {
    pub fn load_pbuffer(dir: &Path, width: i32, height: i32) -> Result<Self> {
        let egl_path = dir.join("libEGL.dll");
        let gles_path = dir.join("libGLESv2.dll");
        let c_egl = CString::new(egl_path.to_string_lossy().as_bytes())?;
        let c_gles = CString::new(gles_path.to_string_lossy().as_bytes())?;

        let egl_module = unsafe {
            LoadLibraryExA(c_egl.as_ptr() as *const u8, std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH)
        };
        anyhow::ensure!(!egl_module.is_null(), "Failed to load {:?}", egl_path);

        let gles_module = unsafe {
            LoadLibraryExA(c_gles.as_ptr() as *const u8, std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH)
        };
        if gles_module.is_null() {
            unsafe { FreeLibrary(egl_module) };
            anyhow::bail!("Failed to load {:?}", gles_path);
        }

        unsafe {
            let get_display: FnEglGetDisplay = load_sym(egl_module, b"eglGetDisplay\0")?;
            let initialize: FnEglInitialize = load_sym(egl_module, b"eglInitialize\0")?;
            let terminate: FnEglTerminate = load_sym(egl_module, b"eglTerminate\0")?;
            let query_string: FnEglQueryString = load_sym(egl_module, b"eglQueryString\0")?;
            let choose_config: FnEglChooseConfig = load_sym(egl_module, b"eglChooseConfig\0")?;
            let create_pbuffer: FnEglCreatePbufferSurface = load_sym(egl_module, b"eglCreatePbufferSurface\0")?;
            let destroy_surface: FnEglDestroySurface = load_sym(egl_module, b"eglDestroySurface\0")?;
            let create_context: FnEglCreateContext = load_sym(egl_module, b"eglCreateContext\0")?;
            let destroy_context: FnEglDestroyContext = load_sym(egl_module, b"eglDestroyContext\0")?;
            let make_current: FnEglMakeCurrent = load_sym(egl_module, b"eglMakeCurrent\0")?;

            let gl_clear_color: FnGlClearColor = load_sym(gles_module, b"glClearColor\0")?;
            let gl_clear: FnGlClear = load_sym(gles_module, b"glClear\0")?;
            let gl_read_pixels: FnGlReadPixels = load_sym(gles_module, b"glReadPixels\0")?;

            let display = get_display(EGL_DEFAULT_DISPLAY);
            anyhow::ensure!(!display.is_null(), "eglGetDisplay returned NULL");

            let mut major = 0;
            let mut minor = 0;
            anyhow::ensure!(initialize(display, &mut major, &mut minor) != 0, "eglInitialize failed");

            let cfg_attribs = [
                EGL_RED_SIZE, 8,
                EGL_GREEN_SIZE, 8,
                EGL_BLUE_SIZE, 8,
                EGL_ALPHA_SIZE, 8,
                EGL_SURFACE_TYPE, EGL_PBUFFER_BIT,
                EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                EGL_NONE,
            ];
            let mut config: EglConfig = std::ptr::null_mut();
            let mut num_cfg = 0;
            anyhow::ensure!(
                choose_config(display, cfg_attribs.as_ptr(), &mut config, 1, &mut num_cfg) != 0 && num_cfg > 0,
                "eglChooseConfig failed"
            );

            let pbuf_attribs = [EGL_WIDTH, width, EGL_HEIGHT, height, EGL_NONE];
            let surface = create_pbuffer(display, config, pbuf_attribs.as_ptr());
            anyhow::ensure!(!surface.is_null(), "eglCreatePbufferSurface failed");

            let ctx_attribs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            let context = create_context(display, config, std::ptr::null_mut(), ctx_attribs.as_ptr());
            anyhow::ensure!(!context.is_null(), "eglCreateContext failed");

            anyhow::ensure!(make_current(display, surface, surface, context) != 0, "eglMakeCurrent failed");

            Ok(Self {
                egl_module,
                gles_module,
                display,
                surface,
                context,
                egl_terminate: terminate,
                egl_destroy_surface: destroy_surface,
                egl_destroy_context: destroy_context,
                egl_make_current: make_current,
                egl_query_string: query_string,
                gl_clear_color,
                gl_clear,
                gl_read_pixels,
                major,
                minor,
                width,
                height,
            })
        }
    }

    pub fn make_current(&self) -> bool {
        unsafe { (self.egl_make_current)(self.display, self.surface, self.surface, self.context) != 0 }
    }

    pub fn clear_and_read_rgba(&self, r: f32, g: f32, b: f32, a: f32) -> Vec<u8> {
        let mut pixels = vec![0u8; (self.width * self.height * 4) as usize];
        unsafe {
            (self.gl_clear_color)(r, g, b, a);
            (self.gl_clear)(GL_COLOR_BUFFER_BIT);
            (self.gl_read_pixels)(
                0,
                0,
                self.width,
                self.height,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                pixels.as_mut_ptr() as *mut c_void,
            );
        }
        pixels
    }

    pub fn vendor(&self) -> String {
        self.query(EGL_VENDOR)
    }

    pub fn version(&self) -> String {
        self.query(EGL_VERSION)
    }

    fn query(&self, name: EglInt) -> String {
        let ptr = unsafe { (self.egl_query_string)(self.display, name) };
        if ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
        }
    }
}

impl Drop for AngleEgl {
    fn drop(&mut self) {
        unsafe {
            (self.egl_make_current)(
                self.display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            (self.egl_destroy_context)(self.display, self.context);
            (self.egl_destroy_surface)(self.display, self.surface);
            (self.egl_terminate)(self.display);
            FreeLibrary(self.gles_module);
            FreeLibrary(self.egl_module);
        }
    }
}

unsafe fn load_sym<T>(module: *mut c_void, name: &[u8]) -> Result<T> {
    let proc = GetProcAddress(module, name.as_ptr())
        .with_context(|| format!("Missing symbol {:?}", CStr::from_bytes_with_nul(name)))?;
    Ok(std::mem::transmute_copy(&proc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn angle_egl_renders_gles2_pbuffer_on_gpu() {
        let libs = Path::new(r"C:\Nothing\FerrumDroid\libs");
        if !libs.join("libEGL.dll").exists() {
            return;
        }
        let egl = AngleEgl::load_pbuffer(libs, 4, 4).expect("AngleEgl failed to initialize");
        assert!(egl.major >= 1);
        assert!(!egl.vendor().is_empty());

        let px = egl.clear_and_read_rgba(1.0, 0.0, 0.0, 1.0);
        assert_eq!(px.len(), 64);
        assert_eq!(&px[0..4], &[255, 0, 0, 255]);
    }
}
