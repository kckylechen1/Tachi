use crate::managed_run_control::windows_status::{
    delete_by_handle, handle_path, open_relative, rename_child, validate_directory,
    AnchoredRunStatusOpenError, DirectoryAuthority,
};
use crate::remote_a2a::windows::{check_acl, regular};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    FILE_WRITE_THROUGH,
};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
};

#[derive(Clone)]
pub(super) struct Dir {
    anchor: std::sync::Arc<DirectoryAuthority>,
    live: bool,
}

impl Dir {
    pub fn open(path: &Path, live: bool) -> io::Result<Self> {
        let anchor = DirectoryAuthority::open(path, READ_CONTROL).map_err(|e| match e {
            AnchoredRunStatusOpenError::Absent => io::ErrorKind::NotFound.into(),
            other => io::Error::other(other.to_string()),
        })?;
        if live {
            check_acl(anchor.directory(), true, false)?;
        }
        Ok(Self {
            anchor: std::sync::Arc::new(anchor),
            live,
        })
    }

    pub fn child(&self, name: &str, create: bool) -> io::Result<Self> {
        let child = open_relative(
            self.anchor.directory(),
            name.as_ref(),
            READ_CONTROL,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            if create { FILE_OPEN_IF } else { FILE_OPEN },
            FILE_DIRECTORY_FILE,
            None,
        )?;
        validate_directory(&child).map_err(|e| io::Error::other(e.to_string()))?;
        Self::open(&handle_path(&child).map_err(io::Error::other)?, self.live)
    }

    pub fn sync(&self) -> io::Result<()> {
        // NTFS publication uses FILE_WRITE_THROUGH and flushes the renamed handle.
        Ok(())
    }

    pub fn entries(&self, limit: usize) -> io::Result<Vec<(String, bool)>> {
        let mut entries = Vec::new();
        let path = handle_path(self.anchor.directory()).map_err(io::Error::other)?;
        for entry in std::fs::read_dir(path)? {
            if entries.len() >= limit {
                return Err(io::Error::other("workspace entry limit"));
            }
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| io::Error::other("invalid workspace name"))?;
            entries.push((name, entry.file_type()?.is_dir()));
        }
        Ok(entries)
    }

    fn checked(
        &self,
        name: &str,
        limit: usize,
        delete: bool,
    ) -> io::Result<Option<(File, Vec<u8>)>> {
        let file = match open_relative(
            self.anchor.directory(),
            name.as_ref(),
            GENERIC_READ | if delete { DELETE } else { 0 },
            FILE_SHARE_READ,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
            None,
        ) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        regular(&file)?;
        if self.live {
            check_acl(&file, true, false)?;
        }
        let mut bytes = Vec::new();
        (&file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "workspace size limit",
            ));
        }
        Ok(Some((file, bytes)))
    }

    pub fn read(&self, name: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        Ok(self.checked(name, limit, false)?.map(|(_, bytes)| bytes))
    }

    pub fn read_with_mode(
        &self,
        name: &str,
        limit: usize,
    ) -> io::Result<Option<(Vec<u8>, Option<u32>)>> {
        Ok(self.read(name, limit)?.map(|bytes| (bytes, None)))
    }

    pub fn mode(&self, _name: &str) -> io::Result<Option<u32>> {
        Ok(None)
    }

    pub fn change(
        &self,
        name: &str,
        temp: &str,
        expected: Option<&[u8]>,
        next: Option<&[u8]>,
        _mode: Option<u32>,
    ) -> io::Result<()> {
        let verify = || {
            let old = match self.checked(name, expected.map_or(0, <[u8]>::len), next.is_none()) {
                Ok(old) => old,
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "workspace target changed",
                    ))
                }
                Err(err) => return Err(err),
            };
            if old.as_ref().map(|(_, bytes)| bytes.as_slice()) != expected {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "workspace target changed",
                ));
            }
            Ok(old.map(|(file, _)| file))
        };
        let Some(bytes) = next else {
            if let Some(file) = verify()? {
                delete_by_handle(&file)?;
            }
            return Ok(());
        };
        let parent = self.anchor.directory();
        let mut file = open_relative(
            parent,
            temp.as_ref(),
            GENERIC_WRITE | READ_CONTROL | DELETE,
            FILE_SHARE_READ,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE | FILE_WRITE_THROUGH,
            None,
        )?;
        let result = (|| {
            regular(&file)?;
            if self.live {
                check_acl(&file, true, false)?;
            }
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(verify()?);
            rename_child(&file, parent, name, expected.is_some()).map_err(io::Error::other)
        })();
        if result.is_err() {
            let _ = delete_by_handle(&file);
        }
        result?;
        file.sync_all()
    }
}
