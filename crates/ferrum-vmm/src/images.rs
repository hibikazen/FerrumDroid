use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct ImageInventory {
    pub dir: PathBuf,
    pub kernel: Option<PathBuf>,
    pub initrd: Option<PathBuf>,
    pub system_disk: Option<PathBuf>,
    pub userdata_disk: Option<PathBuf>,
}

/// Inspects the given directory for Android/Linux guest boot artifacts.
pub fn scan_image_dir(dir: &Path) -> ImageInventory {
    let pick = |name: &str| {
        let p = dir.join(name);
        p.exists().then_some(p)
    };
    ImageInventory {
        dir: dir.to_path_buf(),
        kernel: pick("bzImage"),
        initrd: pick("initrd.img"),
        system_disk: pick("system.img"),
        userdata_disk: pick("userdata.img"),
    }
}

/// Creates a sparse raw disk image (`userdata.img`) of `size_mb` MiB if it does not exist.
pub fn ensure_sparse_disk(path: &Path, size_mb: u64) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let f = File::create(path).with_context(|| format!("Failed to create {:?}", path))?;
    f.set_len(size_mb * 1024 * 1024)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_disk_creation_and_scan_works() {
        let tmp_dir = std::env::temp_dir().join("ferrumdroid_img_test");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let disk = tmp_dir.join("userdata.img");
        ensure_sparse_disk(&disk, 16).unwrap();
        let inv = scan_image_dir(&tmp_dir);
        assert_eq!(inv.userdata_disk.as_deref(), Some(disk.as_path()));
        assert!(inv.kernel.is_none());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
