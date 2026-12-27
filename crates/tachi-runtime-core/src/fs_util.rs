//! Shared leaf filesystem, home-resolution, and validation helpers.

use std::path::{Path, PathBuf};

/// Flush the parent directory entry after a rename on Unix platforms.
pub fn sync_parent_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            let dir = std::fs::File::open(parent)
                .map_err(|e| format!("open parent dir {}: {e}", parent.display()))?;
            dir.sync_all()
                .map_err(|e| format!("fsync parent dir {}: {e}", parent.display()))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Rename a completed private artifact into its deterministic name without
/// replacing an entry that another process may have reserved. macOS and Linux
/// provide the required kernel primitive; the hard-link fallback is also
/// exclusive and is only used on platforms without either primitive.
pub fn atomic_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let from = CString::new(from.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in source path")
        })?;
        let to = CString::new(to.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in target path")
        })?;
        let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let from = CString::new(from.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in source path")
        })?;
        let to = CString::new(to.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in target path")
        })?;
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        std::fs::hard_link(from, to)?;
        std::fs::remove_file(from)
    }
}

/// Atomically swap two directory entries on macOS/iOS (`renamex_np` with
/// `RENAME_SWAP`) and Linux (`renameat2` with `RENAME_EXCHANGE`).
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
pub fn atomic_exchange_paths(left: &Path, right: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let left = CString::new(left.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in left swap path")
    })?;
    let right = CString::new(right.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in right swap path")
    })?;
    // SAFETY: both C strings are live and NUL-terminated for the duration of
    // the syscall; neither pointer is retained after the call returns.
    let rc = unsafe {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            libc::renamex_np(left.as_ptr(), right.as_ptr(), libc::RENAME_SWAP)
        }
        #[cfg(target_os = "linux")]
        {
            libc::renameat2(
                libc::AT_FDCWD,
                left.as_ptr(),
                libc::AT_FDCWD,
                right.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        }
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Atomically swap two directory entries (unsupported outside macOS/iOS/Linux).
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
pub fn atomic_exchange_paths(_left: &Path, _right: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic path exchange is unavailable on this platform",
    ))
}

/// Atomically replace a file by writing a synced `0o600` same-directory temp
/// file first, running `after_rename` on the target path, and syncing the
/// parent directory.
pub fn write_owner_only_file_atomic_with_hook<F>(
    path: &Path,
    bytes: &[u8],
    after_rename: F,
) -> Result<(), String>
where
    F: FnOnce(&Path) -> Result<(), String>,
{
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create parent dir: {e}"))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("tachi-file");
    let tmp_path = path.with_file_name(format!(
        "{file_name}.tmp.{}",
        uuid::Uuid::new_v4().as_simple()
    ));

    let result = (|| {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .map_err(|e| format!("open temp {}: {e}", tmp_path.display()))?
        };
        #[cfg(not(unix))]
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("open temp {}: {e}", tmp_path.display()))?;

        use std::io::Write;
        file.write_all(bytes)
            .map_err(|e| format!("write temp {}: {e}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("fsync temp {}: {e}", tmp_path.display()))?;
        drop(file);

        std::fs::rename(&tmp_path, path).map_err(|e| {
            format!(
                "rename temp {} -> {}: {e}",
                tmp_path.display(),
                path.display()
            )
        })?;
        after_rename(path)?;
        sync_parent_dir(path)
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

/// Atomically replace a file by writing a synced same-directory temp file first.
pub fn write_owner_only_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_owner_only_file_atomic_with_hook(path, bytes, |_| Ok(()))
}

/// Classification and subsequent payload reads share this exact descriptor.
/// Only the selected field is materialized; all other values are streamed away.
pub fn read_reserved_field<T: serde::de::DeserializeOwned>(
    file: &mut std::fs::File,
    field: &str,
    limit: usize,
) -> Result<Option<T>, String> {
    use std::io::{Read, Seek};
    if file
        .metadata()
        .map_err(|_| "work ownership is unavailable")?
        .len()
        > limit as u64
    {
        return Err("work ownership is unavailable".into());
    }
    file.rewind().map_err(|_| "work ownership is unavailable")?;
    let mut reader = std::io::Read::by_ref(file).take(limit as u64 + 1);
    let mut deserializer = serde_json::Deserializer::from_reader(&mut reader);
    let value = serde::de::DeserializeSeed::deserialize(
        ReservedField::<T> {
            field,
            marker: std::marker::PhantomData,
        },
        &mut deserializer,
    )
    .map_err(|_| "work ownership is unavailable")?;
    deserializer
        .end()
        .map_err(|_| "work ownership is unavailable")?;
    if reader.limit() == 0 {
        return Err("work ownership is unavailable".into());
    }
    file.rewind().map_err(|_| "work ownership is unavailable")?;
    Ok(value)
}

struct ReservedField<'a, T> {
    field: &'a str,
    marker: std::marker::PhantomData<T>,
}

impl<'de, T: serde::Deserialize<'de>> serde::de::DeserializeSeed<'de> for ReservedField<'_, T> {
    type Value = Option<T>;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for ReservedField<'_, T> {
    type Value = Option<T>;
    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a receipt object")
    }
    fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut found = false;
        let mut result = None;
        while let Some(key) = map.next_key::<String>()? {
            if key == self.field {
                if found {
                    return Err(serde::de::Error::custom("duplicate reserved field"));
                }
                found = true;
                // Explicit null is malformed, never an unsealed legacy marker.
                result = Some(map.next_value::<T>()?);
            } else {
                map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        Ok(result)
    }
}

pub fn resolve_home_arg(home: Option<PathBuf>) -> Result<PathBuf, String> {
    home.or_else(dirs::home_dir)
        .ok_or_else(|| "Cannot determine home directory".to_string())
}

pub fn normalize_supported_values<'a>(
    raw_values: &[String],
    supported: &'a [&'a str],
    value_label: &str,
) -> Result<Vec<&'a str>, String> {
    if raw_values.is_empty() {
        return Ok(supported.to_vec());
    }

    let mut out = Vec::new();
    for raw in raw_values {
        let normalized = raw.trim().to_ascii_lowercase();
        let Some(supported_value) = supported
            .iter()
            .copied()
            .find(|candidate| *candidate == normalized)
        else {
            return Err(format!(
                "unsupported {value_label} '{raw}'. Supported: {}",
                supported.join(", ")
            ));
        };
        if !out.contains(&supported_value) {
            out.push(supported_value);
        }
    }
    Ok(out)
}

#[cfg(all(test, any(target_os = "macos", target_os = "ios", target_os = "linux")))]
mod tests {
    use super::atomic_exchange_paths;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    #[test]
    fn atomic_exchange_paths_swaps_contents_and_rejects_nul() {
        let dir = std::env::temp_dir().join(format!(
            "tachi-fs-util-exchange-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().as_simple()
        ));
        std::fs::create_dir(&dir).expect("temp dir");
        let left = dir.join("left.txt");
        let right = dir.join("right.txt");
        std::fs::write(&left, b"alpha").expect("write left");
        std::fs::write(&right, b"beta").expect("write right");

        atomic_exchange_paths(&left, &right).expect("exchange paths");
        assert_eq!(std::fs::read(&left).expect("read left"), b"beta");
        assert_eq!(std::fs::read(&right).expect("read right"), b"alpha");

        let nul_path = Path::new(OsStr::from_bytes(b"bad\0path"));
        let err = atomic_exchange_paths(nul_path, &right).expect_err("NUL path must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
