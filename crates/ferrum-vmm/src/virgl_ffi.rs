use std::ffi::{c_void, CStr, CString};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::{FreeLibrary, HWND};
use windows_sys::Win32::Graphics::Gdi::{GetDC, ReleaseDC, HDC};
use windows_sys::Win32::Graphics::OpenGL::{
    wglCreateContext, wglDeleteContext, wglGetCurrentContext, wglMakeCurrent, wglShareLists,
    ChoosePixelFormat, SetPixelFormat, HGLRC, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW,
    PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExA, LOAD_WITH_ALTERED_SEARCH_PATH,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExA, DestroyWindow, WS_OVERLAPPEDWINDOW,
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

#[repr(C)]
pub struct VirglIovec {
    pub iov_base: *mut c_void,
    pub iov_len: usize,
}

#[repr(C)]
pub struct VirglBox {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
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
type FnVirglRendererFillCaps =
    unsafe extern "C" fn(set: u32, version: u32, caps: *mut c_void);
type FnVirglRendererResourceAttachIov =
    unsafe extern "C" fn(res_handle: i32, iov: *mut VirglIovec, num_iovs: i32) -> i32;
type FnVirglRendererTransferWriteIov = unsafe extern "C" fn(
    handle: u32,
    ctx_id: u32,
    level: i32,
    stride: u32,
    layer_stride: u32,
    box_: *mut VirglBox,
    offset: u64,
    iovec: *mut VirglIovec,
    iovec_cnt: u32,
) -> i32;
type FnVirglRendererTransferReadIov = unsafe extern "C" fn(
    handle: u32,
    ctx_id: u32,
    level: u32,
    stride: u32,
    layer_stride: u32,
    box_: *mut VirglBox,
    offset: u64,
    iov: *mut VirglIovec,
    iovec_cnt: i32,
) -> i32;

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
    fill_caps: FnVirglRendererFillCaps,
    resource_attach_iov: FnVirglRendererResourceAttachIov,
    transfer_write_iov: FnVirglRendererTransferWriteIov,
    transfer_read_iov: FnVirglRendererTransferReadIov,
    initialized: bool,
    cookie: *mut c_void,
    wgl_hdc: HDC,
    wgl_hglrc: HGLRC,
    _cbs_guard: Option<Box<VirglRendererCallbacks>>,
    _wgl_guard: Option<Box<dyn std::any::Any + Send>>,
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
                fill_caps: load_sym(module, b"virgl_renderer_fill_caps\0")?,
                resource_attach_iov: load_sym(module, b"virgl_renderer_resource_attach_iov\0")?,
                transfer_write_iov: load_sym(module, b"virgl_renderer_transfer_write_iov\0")?,
                transfer_read_iov: load_sym(module, b"virgl_renderer_transfer_read_iov\0")?,
                initialized: false,
                cookie: 1usize as *mut c_void,
                wgl_hdc: std::ptr::null_mut(),
                wgl_hglrc: std::ptr::null_mut(),
                _cbs_guard: None,
                _wgl_guard: None,
            })
        }
    }

    pub fn init_with_wgl(&mut self) -> i32 {
        struct WglCtx {
            hwnd: HWND,
            hdc: HDC,
            hglrc: HGLRC,
            owns_window: bool,
        }
        unsafe impl Send for WglCtx {}
        impl Drop for WglCtx {
            fn drop(&mut self) {
                unsafe {
                    wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
                    wglDeleteContext(self.hglrc);
                    if self.owns_window {
                        ReleaseDC(self.hwnd, self.hdc);
                        DestroyWindow(self.hwnd);
                    }
                }
            }
        }

        unsafe fn create_wgl() -> Option<Box<WglCtx>> {
            let class = b"STATIC\0";
            let title = b"FerrumVirgl\0";
            let hwnd = CreateWindowExA(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                64,
                64,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return None;
            }
            let hdc = GetDC(hwnd);
            let mut pfd: PIXELFORMATDESCRIPTOR = std::mem::zeroed();
            pfd.nSize = std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16;
            pfd.nVersion = 1;
            pfd.dwFlags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
            pfd.iPixelType = PFD_TYPE_RGBA;
            pfd.cColorBits = 32;
            pfd.cDepthBits = 24;
            pfd.cStencilBits = 8;
            let pf = ChoosePixelFormat(hdc, &pfd);
            if pf == 0 || SetPixelFormat(hdc, pf, &pfd) == 0 {
                ReleaseDC(hwnd, hdc);
                DestroyWindow(hwnd);
                return None;
            }
            let hglrc = wglCreateContext(hdc);
            if hglrc.is_null() {
                ReleaseDC(hwnd, hdc);
                DestroyWindow(hwnd);
                return None;
            }
            wglMakeCurrent(hdc, hglrc);
            Some(Box::new(WglCtx { hwnd, hdc, hglrc, owns_window: true }))
        }

        struct CookieState {
            primary_hdc: HDC,
            primary_hglrc: HGLRC,
        }

        unsafe extern "C" fn write_fence(_cookie: *mut c_void, _fence: u32) {}
        unsafe extern "C" fn create_gl_context(
            cookie: *mut c_void,
            _scanout_idx: i32,
            _param: *mut c_void,
        ) -> *mut c_void {
            let st = &*(cookie as *const CookieState);
            if !st.primary_hdc.is_null() && !st.primary_hglrc.is_null() {
                let hglrc = wglCreateContext(st.primary_hdc);
                if !hglrc.is_null() {
                    wglShareLists(st.primary_hglrc, hglrc);
                    return Box::into_raw(Box::new(WglCtx {
                        hwnd: std::ptr::null_mut(),
                        hdc: st.primary_hdc,
                        hglrc,
                        owns_window: false,
                    })) as *mut c_void;
                }
            }
            match create_wgl() {
                Some(ctx) => Box::into_raw(ctx) as *mut c_void,
                None => std::ptr::null_mut(),
            }
        }
        unsafe extern "C" fn destroy_gl_context(_cookie: *mut c_void, ctx: *mut c_void) {
            if !ctx.is_null() {
                drop(Box::from_raw(ctx as *mut WglCtx));
            }
        }
        unsafe extern "C" fn make_current(
            _cookie: *mut c_void,
            _scanout_idx: i32,
            ctx: *mut c_void,
        ) -> i32 {
            if ctx.is_null() {
                wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
                return 0;
            }
            let b = &*(ctx as *const WglCtx);
            if wglMakeCurrent(b.hdc, b.hglrc) != 0 {
                0
            } else {
                -1
            }
        }

        let primary = unsafe { create_wgl() };
        let (phdc, phglrc) = match &primary {
            Some(p) => (p.hdc, p.hglrc),
            None => (std::ptr::null_mut(), std::ptr::null_mut()),
        };
        let cookie_box = Box::into_raw(Box::new(CookieState {
            primary_hdc: phdc,
            primary_hglrc: phglrc,
        }));
        self.cookie = cookie_box as *mut c_void;
        let mut cbs = Box::new(VirglRendererCallbacks {
            version: 1,
            write_fence: Some(write_fence),
            create_gl_context: Some(create_gl_context),
            destroy_gl_context: Some(destroy_gl_context),
            make_current: Some(make_current),
            get_drm_fd: None,
        });
        let rc = unsafe { (self.init)(self.cookie, 0, &mut *cbs) };
        if rc == 0 {
            self.initialized = true;
            self._cbs_guard = Some(cbs);
            if let Some(p) = primary {
                self.wgl_hdc = p.hdc;
                self.wgl_hglrc = p.hglrc;
                self._wgl_guard = Some(p);
                // Release from init thread so the vCPU thread can bind it via ensure_current().
                unsafe {
                    wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
                }
            }
        }
        rc
    }

    /// Ensures the WGL OpenGL context is current on the calling thread (e.g. vCPU thread).
    pub fn ensure_current(&self) {
        if !self.wgl_hglrc.is_null() && !self.wgl_hdc.is_null() {
            unsafe {
                if wglGetCurrentContext() != self.wgl_hglrc {
                    wglMakeCurrent(self.wgl_hdc, self.wgl_hglrc);
                }
            }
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

    pub fn fill_caps(&self, set: u32, version: u32, out: &mut [u8]) {
        unsafe {
            (self.fill_caps)(set, version, out.as_mut_ptr() as *mut c_void);
        }
    }

    pub fn resource_attach_iov(&self, res_handle: i32, iovs: &mut [VirglIovec]) -> i32 {
        unsafe { (self.resource_attach_iov)(res_handle, iovs.as_mut_ptr(), iovs.len() as i32) }
    }

    pub fn transfer_write_iov(
        &self,
        handle: u32,
        ctx_id: u32,
        level: i32,
        stride: u32,
        layer_stride: u32,
        mut bx: VirglBox,
        offset: u64,
        iovs: &mut [VirglIovec],
    ) -> i32 {
        unsafe {
            (self.transfer_write_iov)(
                handle,
                ctx_id,
                level,
                stride,
                layer_stride,
                &mut bx,
                offset,
                iovs.as_mut_ptr(),
                iovs.len() as u32,
            )
        }
    }

    pub fn transfer_read_iov(
        &self,
        handle: u32,
        ctx_id: u32,
        level: u32,
        stride: u32,
        layer_stride: u32,
        mut bx: VirglBox,
        offset: u64,
        iovs: &mut [VirglIovec],
    ) -> i32 {
        unsafe {
            (self.transfer_read_iov)(
                handle,
                ctx_id,
                level,
                stride,
                layer_stride,
                &mut bx,
                offset,
                iovs.as_mut_ptr(),
                iovs.len() as i32,
            )
        }
    }

    pub fn poll(&self) {
        unsafe { (self.poll)() };
    }
}

impl Drop for VirglRenderer {
    fn drop(&mut self) {
        unsafe {
            if self.initialized {
                (self.cleanup)(self.cookie);
            }
            self._wgl_guard = None;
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
        let mut virgl = VirglRenderer::load_from_dir(libs)
            .expect("Failed to load libvirglrenderer-1.dll");
        let rc = virgl.init_with_wgl();
        virgl.ensure_current();
        let (ver, size) = virgl.get_cap_set(1);
        eprintln!("calling context_create...");
        let ctx_rc = virgl.context_create(1, "test-ctx");
        eprintln!("virgl init_with_wgl rc={rc}, capset1=(ver={ver}, size={size}), ctx_rc={ctx_rc}");
        assert_eq!(rc, 0);
        assert!(size > 0);
        assert_eq!(ctx_rc, 0);
    }
}
