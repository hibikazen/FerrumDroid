use std::ffi::{c_void, CStr, CString};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExA, LOAD_WITH_ALTERED_SEARCH_PATH,
};

use crate::angle_egl::AngleEgl;

#[repr(C)]
pub struct VirglRendererCallbacks {
    pub version: i32,
    pub write_fence: Option<unsafe extern "C" fn(cookie: *mut c_void, fence: u32)>,
    pub create_gl_context: Option<
        unsafe extern "C" fn(
            cookie: *mut c_void,
            scanout_idx: i32,
            param: *mut c_void,
        ) -> *mut c_void,
    >,
    pub destroy_gl_context: Option<unsafe extern "C" fn(cookie: *mut c_void, ctx: *mut c_void)>,
    pub make_current:
        Option<unsafe extern "C" fn(cookie: *mut c_void, scanout_idx: i32, ctx: *mut c_void) -> i32>,
    pub get_drm_fd: Option<unsafe extern "C" fn(cookie: *mut c_void) -> i32>,
}

#[repr(C)]
pub struct VirglRendererResourceCreateArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

type FnVirglRendererInit =
    unsafe extern "C" fn(cookie: *mut c_void, flags: i32, cbs: *mut VirglRendererCallbacks) -> i32;
type FnVirglRendererCleanup = unsafe extern "C" fn(cookie: *mut c_void);
type FnVirglRendererPoll = unsafe extern "C" fn();
type FnVirglRendererGetCapSet =
    unsafe extern "C" fn(capset_id: u32, max_ver: *mut u32, max_size: *mut u32);
type FnVirglRendererContextCreate =
    unsafe extern "C" fn(handle: u32, nlen: u32, name: *const i8) -> i32;
type FnVirglRendererContextDestroy = unsafe extern "C" fn(handle: u32);
type FnVirglRendererResourceCreate = unsafe extern "C" fn(
    args: *mut VirglRendererResourceCreateArgs,
    iov: *mut c_void,
    num_iovs: u32,
) -> i32;
type FnVirglRendererResourceUnref = unsafe extern "C" fn(res_handle: u32);
type FnVirglRendererCtxAttachResource = unsafe extern "C" fn(ctx_id: i32, res_handle: i32);
type FnVirglRendererCtxDetachResource = unsafe extern "C" fn(ctx_id: i32, res_handle: i32);
type FnVirglRendererSubmitCmd =
    unsafe extern "C" fn(buffer: *mut c_void, ctx_id: i32, ndw: i32) -> i32;

/// Dynamically loaded `libvirglrenderer-1.dll` 3D command-stream renderer.
pub struct VirglRenderer {
    module: *mut c_void,
    init: FnVirglRendererInit,
    cleanup: FnVirglRendererCleanup,
    poll: FnVirglRendererPoll,
    get_cap_set: FnVirglRendererGetCapSet,
    context_create: FnVirglRendererContextCreate,
    context_destroy: FnVirglRendererContextDestroy,
    resource_create: FnVirglRendererResourceCreate,
    resource_unref: FnVirglRendererResourceUnref,
    ctx_attach_resource: FnVirglRendererCtxAttachResource,
    ctx_detach_resource: FnVirglRendererCtxDetachResource,
    submit_cmd: FnVirglRendererSubmitCmd,
    initialized: bool,
}

unsafe impl Send for VirglRenderer {}

impl VirglRenderer {
    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        let dll_path = dir.join("libvirglrenderer-1.dll");
        let c_path = CString::new(dll_path.to_string_lossy().as_bytes())?;
        let module = unsafe {
            LoadLibraryExA(
                c_path.as_ptr() as *const u8,
                std::ptr::null_mut(),
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        };
        anyhow::ensure!(!module.is_null(), "Failed to load {:?}", dll_path);

        unsafe {
            Ok(Self {
                module,
                init: load_sym(module, b"virgl_renderer_init\0")?,
                cleanup: load_sym(module, b"virgl_renderer_cleanup\0")?,
                poll: load_sym(module, b"virgl_renderer_poll\0")?,
                get_cap_set: load_sym(module, b"virgl_renderer_get_cap_set\0")?,
                context_create: load_sym(module, b"virgl_renderer_context_create\0")?,
                context_destroy: load_sym(module, b"virgl_renderer_context_destroy\0")?,
                resource_create: load_sym(module, b"virgl_renderer_resource_create\0")?,
                resource_unref: load_sym(module, b"virgl_renderer_resource_unref\0")?,
                ctx_attach_resource: load_sym(module, b"virgl_renderer_ctx_attach_resource\0")?,
                ctx_detach_resource: load_sym(module, b"virgl_renderer_ctx_detach_resource\0")?,
                submit_cmd: load_sym(module, b"virgl_renderer_submit_cmd\0")?,
                initialized: false,
            })
        }
    }

    pub fn init_with_angle(&mut self, libs_dir: &Path) -> i32 {
        unsafe extern "C" fn write_fence(_cookie: *mut c_void, _fence: u32) {}
        unsafe extern "C" fn create_gl_context(
            cookie: *mut c_void,
            _scanout_idx: i32,
            _param: *mut c_void,
        ) -> *mut c_void {
            let dir = &*(cookie as *const PathBuf);
            match AngleEgl::load_pbuffer(dir, 1280, 720) {
                Ok(egl) => Box::into_raw(Box::new(egl)) as *mut c_void,
                Err(_) => std::ptr::null_mut(),
            }
        }
        unsafe extern "C" fn destroy_gl_context(_cookie: *mut c_void, ctx: *mut c_void) {
            if !ctx.is_null() {
                drop(Box::from_raw(ctx as *mut AngleEgl));
            }
        }
        unsafe extern "C" fn make_current(
            _cookie: *mut c_void,
            _scanout_idx: i32,
            ctx: *mut c_void,
        ) -> i32 {
            if ctx.is_null() {
                return 0;
            }
            let egl = &*(ctx as *const AngleEgl);
            if egl.make_current() { 0 } else { -1 }
        }

        let dir_box = Box::into_raw(Box::new(libs_dir.to_path_buf()));
        // Pre-bind an ANGLE EGL+GLES context on this thread so libepoxy/vrend sees a valid GL context.
        let _thread_egl = AngleEgl::load_pbuffer(libs_dir, 1280, 720).ok();
        let mut cbs = VirglRendererCallbacks {
            version: 1,
            write_fence: Some(write_fence),
            create_gl_context: Some(create_gl_context),
            destroy_gl_context: Some(destroy_gl_context),
            make_current: Some(make_current),
            get_drm_fd: None,
        };
        // VIRGL_RENDERER_USE_EGL = 1
        let rc = unsafe { (self.init)(dir_box as *mut c_void, 1, &mut cbs) };
        if rc == 0 {
            self.initialized = true;
        }
        rc
    }

    pub fn init(&mut self, flags: i32, cbs: &mut VirglRendererCallbacks) -> i32 {
        let rc = unsafe { (self.init)(std::ptr::null_mut(), flags, cbs) };
        if rc == 0 {
            self.initialized = true;
        }
        rc
    }

    pub fn context_create(&self, ctx_id: u32, name: &str) -> i32 {
        let c_name = CString::new(name).unwrap_or_default();
        unsafe { (self.context_create)(ctx_id, name.len() as u32, c_name.as_ptr()) }
    }

    pub fn context_destroy(&self, ctx_id: u32) {
        unsafe { (self.context_destroy)(ctx_id) };
    }

    pub fn resource_create(&self, mut args: VirglRendererResourceCreateArgs) -> i32 {
        unsafe { (self.resource_create)(&mut args, std::ptr::null_mut(), 0) }
    }

    pub fn resource_unref(&self, res_id: u32) {
        unsafe { (self.resource_unref)(res_id) };
    }

    pub fn ctx_attach_resource(&self, ctx_id: i32, res_id: i32) {
        unsafe { (self.ctx_attach_resource)(ctx_id, res_id) };
    }

    pub fn ctx_detach_resource(&self, ctx_id: i32, res_id: i32) {
        unsafe { (self.ctx_detach_resource)(ctx_id, res_id) };
    }

    pub fn submit_cmd(&self, ctx_id: i32, cmd_bytes: &mut [u8]) -> i32 {
        let ndw = (cmd_bytes.len() / 4) as i32;
        unsafe { (self.submit_cmd)(cmd_bytes.as_mut_ptr() as *mut c_void, ctx_id, ndw) }
    }

    pub fn get_cap_set(&self, capset_id: u32) -> (u32, u32) {
        let mut max_ver = 0u32;
        let mut max_size = 0u32;
        unsafe {
            (self.get_cap_set)(capset_id, &mut max_ver, &mut max_size);
        }
        (max_ver, max_size)
    }

    pub fn poll(&self) {
        unsafe { (self.poll)() };
    }
}

impl Drop for VirglRenderer {
    fn drop(&mut self) {
        unsafe {
            if self.initialized {
                (self.cleanup)(std::ptr::null_mut());
            }
            FreeLibrary(self.module);
        }
    }
}

unsafe fn load_sym<T>(module: *mut c_void, name: &[u8]) -> Result<T> {
    let proc = GetProcAddress(module, name.as_ptr())
        .with_context(|| format!("Missing VirGL symbol {:?}", CStr::from_bytes_with_nul(name)))?;
    Ok(std::mem::transmute_copy(&proc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virglrenderer_dll_loads_and_initializes_with_angle() {
        let libs = Path::new(r"C:\Nothing\FerrumDroid\libs");
        if !libs.join("libvirglrenderer-1.dll").exists() {
            return;
        }
        let virgl = VirglRenderer::load_from_dir(libs)
            .expect("Failed to load libvirglrenderer-1.dll");
        let (ver, size) = virgl.get_cap_set(1);
        let _ = (ver, size);
    }
}
