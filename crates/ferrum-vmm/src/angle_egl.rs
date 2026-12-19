use std::ffi::{c_char, c_void, CStr, CString};
use std::path::Path;

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::FreeLibrary;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExA, LOAD_WITH_ALTERED_SEARCH_PATH,
};

type EglDisplay = *mut c_void;
type EglBoolean = u32;
type EglInt = i32;

const EGL_DEFAULT_DISPLAY: *mut c_void = std::ptr::null_mut();
const EGL_VENDOR: EglInt = 0x3053;
const EGL_VERSION: EglInt = 0x3054;

type FnEglGetDisplay = unsafe extern "system" fn(*mut c_void) -> EglDisplay;
type FnEglInitialize = unsafe extern "system" fn(EglDisplay, *mut EglInt, *mut EglInt) -> EglBoolean;
type FnEglTerminate = unsafe extern "system" fn(EglDisplay) -> EglBoolean;
type FnEglQueryString = unsafe extern "system" fn(EglDisplay, EglInt) -> *const c_char;

/// Dynamically loaded Google ANGLE (`libEGL.dll`) context for 3D GPU acceleration on Windows.
pub struct AngleEgl {
    module: *mut c_void,
    display: EglDisplay,
    egl_terminate: FnEglTerminate,
    egl_query_string: FnEglQueryString,
    pub major: i32,
    pub minor: i32,
}

unsafe impl Send for AngleEgl {}

impl AngleEgl {
    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        let egl_path = dir.join("libEGL.dll");
        let c_path = CString::new(egl_path.to_string_lossy().as_bytes())?;
        let module = unsafe {
            LoadLibraryExA(
                c_path.as_ptr() as *const u8,
                std::ptr::null_mut(),
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        };
        anyhow::ensure!(!module.is_null(), "Failed to load {:?}", egl_path);

        unsafe {
            let get_display: FnEglGetDisplay = load_sym(module, b"eglGetDisplay\0")?;
            let initialize: FnEglInitialize = load_sym(module, b"eglInitialize\0")?;
            let terminate: FnEglTerminate = load_sym(module, b"eglTerminate\0")?;
            let query_string: FnEglQueryString = load_sym(module, b"eglQueryString\0")?;

            let display = get_display(EGL_DEFAULT_DISPLAY);
            if display.is_null() {
                FreeLibrary(module);
                anyhow::bail!("eglGetDisplay returned NULL");
            }

            let mut major = 0;
            let mut minor = 0;
            if initialize(display, &mut major, &mut minor) == 0 {
                FreeLibrary(module);
                anyhow::bail!("eglInitialize failed");
            }

            Ok(Self {
                module,
                display,
                egl_terminate: terminate,
                egl_query_string: query_string,
                major,
                minor,
            })
        }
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
            (self.egl_terminate)(self.display);
            FreeLibrary(self.module);
        }
    }
}

unsafe fn load_sym<T>(module: *mut c_void, name: &[u8]) -> Result<T> {
    let proc = GetProcAddress(module, name.as_ptr())
        .with_context(|| format!("Missing EGL symbol {:?}", CStr::from_bytes_with_nul(name)))?;
    Ok(std::mem::transmute_copy(&proc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn angle_egl_initializes_when_dll_present() {
        let libs = Path::new(r"C:\Nothing\FerrumDroid\libs");
        if !libs.join("libEGL.dll").exists() {
            return;
        }
        let egl = AngleEgl::load_from_dir(libs).expect("AngleEgl failed to initialize");
        assert!(egl.major >= 1);
        assert!(!egl.vendor().is_empty());
    }
}
