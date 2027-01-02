use memcore::anchored_fs::{AnchoredDirectory, EntryKind};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Clone)]
pub(super) struct Dir(AnchoredDirectory);

impl Dir {
    pub fn open(path: &Path, _live: bool) -> io::Result<Self> {
        AnchoredDirectory::open_absolute(path).map(Self)
    }

    pub fn child(&self, name: &str, create: bool) -> io::Result<Self> {
        if create {
            let dir = self.0.open_or_create_directory(name.as_ref())?;
            self.0.sync()?;
            Ok(Self(dir))
        } else {
            self.0.open_directory(name.as_ref()).map(Self)
        }
    }

    pub fn sync(&self) -> io::Result<()> {
        self.0.sync()
    }

    pub fn entries(&self, limit: usize) -> io::Result<Vec<(String, bool)>> {
        struct Stream(*mut libc::DIR);
        impl Drop for Stream {
            fn drop(&mut self) {
                // SAFETY: this guard owns the directory stream.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
        let fd = self.0.as_fd().try_clone_to_owned()?;
        // SAFETY: fdopendir takes ownership of this duplicate on success.
        let raw = unsafe { libc::fdopendir(fd.as_raw_fd()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(fd);
        let stream = Stream(raw);
        let mut entries = Vec::new();
        loop {
            // SAFETY: errno is thread local. Copy each name before calling readdir again.
            let entry = unsafe {
                #[cfg(target_os = "macos")]
                {
                    *libc::__error() = 0;
                }
                #[cfg(target_os = "linux")]
                {
                    *libc::__errno_location() = 0;
                }
                libc::readdir(stream.0)
            };
            if entry.is_null() {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(0) {
                    return Err(error);
                }
                break;
            }
            // SAFETY: the stream is live and POSIX names are NUL terminated.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
                .to_str()
                .map_err(io::Error::other)?;
            if matches!(name, "." | "..") {
                continue;
            }
            if entries.len() >= limit {
                return Err(io::Error::other("workspace entry limit"));
            }
            entries.push((
                name.to_owned(),
                self.0.entry_kind(name.as_ref())? == EntryKind::Directory,
            ));
        }
        Ok(entries)
    }

    fn checked(
        &self,
        name: &str,
        limit: usize,
    ) -> io::Result<Option<(std::fs::Metadata, Vec<u8>)>> {
        match self.0.entry_kind(name.as_ref())? {
            EntryKind::Missing => return Ok(None),
            EntryKind::RegularFile => (),
            _ => return Err(io::Error::other("unsafe workspace entry")),
        }
        let value = self
            .0
            .read_regular_file(name.as_ref(), limit)?
            .filter(|(meta, bytes)| meta.nlink() == 1 && meta.len() == bytes.len() as u64)
            .ok_or_else(|| io::Error::other("linked or changing file"))?;
        Ok(Some(value))
    }

    pub fn read(&self, name: &str, limit: usize) -> io::Result<Option<Vec<u8>>> {
        Ok(self.checked(name, limit)?.map(|(_, data)| data))
    }

    pub fn read_with_mode(
        &self,
        name: &str,
        limit: usize,
    ) -> io::Result<Option<(Vec<u8>, Option<u32>)>> {
        Ok(self
            .checked(name, limit)?
            .map(|(meta, data)| (data, Some(meta.mode() & 0o777))))
    }

    pub fn mode(&self, name: &str) -> io::Result<Option<u32>> {
        Ok(self
            .checked(name, super::MAX_BYTES)?
            .map(|(meta, _)| meta.mode() & 0o777))
    }

    pub fn change(
        &self,
        name: &str,
        temp: &str,
        expected: Option<&[u8]>,
        next: Option<&[u8]>,
        mode: Option<u32>,
    ) -> io::Result<()> {
        let verify = || {
            let current = match self.checked(name, expected.map_or(0, <[u8]>::len)) {
                Ok(current) => current,
                Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "workspace target changed",
                    ))
                }
                Err(err) => return Err(err),
            };
            if current.as_ref().map(|(_, bytes)| bytes.as_slice()) != expected {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "workspace target changed",
                ));
            }
            Ok(current.map(|(meta, _)| meta))
        };
        let Some(data) = next else {
            let Some(meta) = verify()? else { return Ok(()) };
            let removed = self.0.remove_file_if_matching(
                name.as_ref(),
                Some((meta.dev(), meta.ino())),
                Some(temp.as_ref()),
                None::<fn(&[u8]) -> bool>,
            )?;
            return if removed == Some(true) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "workspace target changed",
                ))
            };
        };
        let parent = self.0.as_fd().as_raw_fd();
        let tmp = CString::new(temp)?;
        let target = CString::new(name)?;
        // SAFETY: both names are validated single components under the pinned parent.
        let fd = unsafe {
            libc::openat(
                parent,
                tmp.as_ptr(),
                libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this is the newly created file's sole descriptor.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let result = (|| {
            file.write_all(data)?;
            let current = verify()?;
            if let Some(bits) = mode.or_else(|| current.as_ref().map(|meta| meta.mode() & 0o777)) {
                // SAFETY: file owns a valid open descriptor; mask strips setuid/setgid/sticky bits.
                if unsafe { libc::fchmod(file.as_raw_fd(), (bits & 0o777) as libc::mode_t) } != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            file.sync_all()?;
            // SAFETY: both names are relative to the same retained directory.
            let rc = unsafe {
                if current.is_some() {
                    libc::renameat(parent, tmp.as_ptr(), parent, target.as_ptr())
                } else {
                    #[cfg(target_os = "linux")]
                    {
                        libc::renameat2(
                            parent,
                            tmp.as_ptr(),
                            parent,
                            target.as_ptr(),
                            libc::RENAME_NOREPLACE,
                        )
                    }
                    #[cfg(target_os = "macos")]
                    {
                        libc::renameatx_np(
                            parent,
                            tmp.as_ptr(),
                            parent,
                            target.as_ptr(),
                            libc::RENAME_EXCL,
                        )
                    }
                    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                    {
                        return Err(io::Error::other("unsupported workspace platform"));
                    }
                }
            };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            self.sync()
        })();
        if result.is_err() {
            let _ = self.0.remove_entry(temp.as_ref());
        }
        result
    }
}
