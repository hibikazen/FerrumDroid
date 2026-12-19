use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct Renderer3dProbe {
    pub lib_egl: Option<PathBuf>,
    pub lib_glesv2: Option<PathBuf>,
    pub lib_virgl: Option<PathBuf>,
}

impl Renderer3dProbe {
    pub fn has_angle(&self) -> bool {
        self.lib_egl.is_some() && self.lib_glesv2.is_some()
    }

    pub fn has_virgl(&self) -> bool {
        self.lib_virgl.is_some()
    }
}

/// Searches standard local and vcpkg directories for Windows 3D renderer DLLs (ANGLE / VirGL).
pub fn probe_3d_renderers(search_dirs: &[PathBuf]) -> Renderer3dProbe {
    let mut probe = Renderer3dProbe::default();
    for dir in search_dirs {
        if probe.lib_egl.is_none() {
            probe.lib_egl = find_in_dir(dir, "libEGL.dll");
        }
        if probe.lib_glesv2.is_none() {
            probe.lib_glesv2 = find_in_dir(dir, "libGLESv2.dll");
        }
        if probe.lib_virgl.is_none() {
            probe.lib_virgl = find_in_dir(dir, "libvirglrenderer-1.dll");
        }
    }
    probe
}

fn find_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let p = dir.join(name);
    p.exists().then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_detects_missing_and_present_dlls() {
        let tmp = std::env::temp_dir().join("ferrumdroid_3d_probe_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("libEGL.dll"), b"stub").unwrap();
        std::fs::write(tmp.join("libGLESv2.dll"), b"stub").unwrap();

        let probe = probe_3d_renderers(&[tmp.clone()]);
        assert!(probe.has_angle());
        assert!(!probe.has_virgl());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
