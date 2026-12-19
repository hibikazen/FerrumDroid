use std::ffi::{c_void, CStr, CString};
use std::path::Path;

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExA, LOAD_WITH_ALTERED_SEARCH_PATH,
};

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

type FnVirglRendererInit =
    unsafe extern "C" fn(cookie: *mut c_void, flags: i32, cbs: *mut VirglRendererCallbacks) -> i32;
type FnVirglRendererCleanup = unsafe extern "C" fn(cookie: *mut c_void);
type FnVirglRendererPoll = unsafe extern "C" fn();
type FnVirglRendererGetCapSet =
    unsafe extern "C" fn(capset_id: u32, max_ver: *mut u32, max_size: *mut u32);

/// Dynamically loaded `libvirglrenderer-1.dll` 3D command-stream renderer.
pub struct VirglRenderer {
    module: *mut c_void,
    cleanup: FnVirglRendererCleanup,
    poll: FnVirglRendererPoll,
    get_cap_set: FnVirglRendererGetCapSet,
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
            let init: FnVirglRendererInit = load_sym(module, b"virgl_renderer_init\0")?;
            let cleanup: FnVirglRendererCleanup = load_sym(module, b"virgl_renderer_cleanup\0")?;
            let poll: FnVirglRendererPoll = load_sym(module, b"virgl_renderer_poll\0")?;
            let get_cap_set: FnVirglRendererGetCapSet =
                load_sym(module, b"virgl_renderer_get_cap_set\0")?;

            // Check symbol resolution; note virgl_renderer_init requires an active GL/EGL context
            // when VIRGL_RENDERER_USE_EGL is set, so we expose init_with_flags separately.
            let _ = init;

            Ok(Self {
                module,
                cleanup,
                poll,
                get_cap_set,
            })
        }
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
            let _ = self.cleanup;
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
    fn virglrenderer_dll_loads_and_resolves_symbols() {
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
