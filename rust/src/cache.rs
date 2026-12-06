use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::template::UrlTemplate;

pub const MAX_TILE_BYTES: usize = 64 * 1024 * 1024;

pub fn ensure_cache_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err("Invalid cache directory ''".to_string());
    }
    fs::create_dir_all(dir)
        .map_err(|e| format!("Invalid cache directory '{}': {e}", dir.display()))?;
    let meta = fs::metadata(dir)
        .map_err(|e| format!("Invalid cache directory '{}': {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("Cache directory {} is not a directory", dir.display()));
    }
    Ok(())
}

pub fn cache_path_for(dir: &Path, tpl: &UrlTemplate, zoom: i32, tx: u32, ty: u32) -> PathBuf {
    dir.join(format!("{:016x}", tpl.hash))
        .join(zoom.to_string())
        .join(tx.to_string())
        .join(format!("{ty}.tile"))
}

pub fn cache_load(path: &Path) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    let len = meta.len();
    if len == 0 || len > MAX_TILE_BYTES as u64 {
        return None;
    }
    let mut buf = Vec::with_capacity(len as usize);
    let n = f.read_to_end(&mut buf).ok()?;
    if n != len as usize {
        return None;
    }
    Some(buf)
}

pub fn cache_store(path: &Path, worker_id: usize, data: &[u8]) {
    let tmp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        worker_id
    ));
    let mut f = match File::create(&tmp) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            match File::create(&tmp) {
                Ok(f) => f,
                Err(e2) => {
                    eprintln!("Can't write cache file {}: {e2}", path.display());
                    return;
                }
            }
        }
        Err(e) => {
            eprintln!("Can't write cache file {}: {e}", path.display());
            return;
        }
    };

    let ok = f.write_all(data).is_ok() && f.flush().is_ok();
    drop(f);
    if ok {
        if let Err(e) = fs::rename(&tmp, path) {
            eprintln!("Can't write cache file {}: {e}", path.display());
            let _ = fs::remove_file(&tmp);
        }
    } else {
        eprintln!("Can't write cache file {}", path.display());
        let _ = fs::remove_file(&tmp);
    }
}
