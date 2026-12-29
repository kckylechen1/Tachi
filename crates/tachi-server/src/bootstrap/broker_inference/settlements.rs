//! Durable, local accounting. Disk history never grants authority to invoke or replay.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
#[cfg(any(not(unix), test))]
use std::fs;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use uuid::Uuid;

const FILE_NAME: &str = "settlements.jsonl";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettlementRecord {
    pub v: u8,
    pub id: String,
    pub epoch: Uuid,
    pub binding: Uuid,
    pub expires_tick: u64,
    pub call_digest_hex: String,
    pub alias: String,
    pub model: String,
    pub agent: String,
    pub purpose: String,
    pub conversation: String,
    pub turn: Uuid,
    pub admitted_at: String,
    pub settled_at: String,
    pub receipt: Value,
}

#[cfg(all(unix, test))]
fn open_private(path: &Path, write: bool) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent dir"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid filename"))?;
    let dir_fd = unix_dir::open_private_dir(parent)?;
    unix_dir::open_private_at(dir_fd.as_raw_fd(), name, write, false)
}

#[cfg(not(unix))]
fn open_private(path: &Path, write: bool) -> io::Result<File> {
    #[cfg(not(windows))]
    let file = fs::OpenOptions::new()
        .read(true)
        .write(write)
        .create(write)
        .truncate(false)
        .open(path)?;
    #[cfg(windows)]
    let file = windows::open(path, write, false)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("expected regular settlement file"));
    }
    Ok(file)
}

#[cfg(unix)]
mod unix_dir {
    use super::{io, File, Path};
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, Instant};

    const LOCK_TIMEOUT: Duration = Duration::from_millis(500);
    const LOCK_RETRY_STEP: Duration = Duration::from_millis(25);

    pub(super) fn open_private_dir(dir: &Path) -> io::Result<OwnedFd> {
        let c_path = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid directory path"))?;
        // SAFETY: c_path is a valid NUL-terminated path and flags request an unfollowed directory fd.
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw was just returned by open(2) and is exclusively owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: stat buffer is zeroed before fstat(2) populates it.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: geteuid has no preconditions.
        let owner = unsafe { libc::geteuid() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || st.st_uid != owner
            || (st.st_mode & 0o077) != 0
        {
            return Err(io::Error::other(
                "expected owner-only private inference directory",
            ));
        }
        Ok(fd)
    }

    pub(super) fn open_private_at(
        dir_fd: RawFd,
        name: &str,
        write: bool,
        create_new: bool,
    ) -> io::Result<File> {
        if name.is_empty() || name.contains('/') || name.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid settlement filename",
            ));
        }
        let c_name = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid filename"))?;
        let mut flags = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        flags |= if write {
            libc::O_RDWR | libc::O_CREAT | if create_new { libc::O_EXCL } else { 0 }
        } else {
            libc::O_RDONLY
        };
        // SAFETY: dir_fd is a valid directory fd and c_name is a valid NUL-terminated single segment.
        let raw = unsafe { libc::openat(dir_fd, c_name.as_ptr(), flags, 0o600 as libc::c_uint) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw was just returned by openat(2) and is exclusively owned by File.
        let file = unsafe { File::from_raw_fd(raw) };
        let meta = file.metadata()?;
        // SAFETY: geteuid has no preconditions.
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o600
        {
            return Err(io::Error::other(
                "expected single-link owner-only settlement file",
            ));
        }
        Ok(file)
    }

    pub(super) fn acquire_lock_bounded(lock: &File) -> io::Result<()> {
        let deadline = Instant::now() + LOCK_TIMEOUT;
        loop {
            // SAFETY: lock owns this descriptor for the duration of the append/compaction.
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(err);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "settlement ledger lock timed out",
                ));
            }
            std::thread::sleep(LOCK_RETRY_STEP.min(deadline - now));
        }
    }

    pub(super) fn rename_at(dir_fd: RawFd, from: &str, to: &str) -> io::Result<()> {
        let c_from = CString::new(from)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid source name"))?;
        let c_to = CString::new(to)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid target name"))?;
        // SAFETY: dir_fd is valid and both names are NUL-terminated single segments.
        if unsafe { libc::renameat(dir_fd, c_from.as_ptr(), dir_fd, c_to.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn unlink_at(dir_fd: RawFd, name: &str) {
        if let Ok(c_name) = CString::new(name) {
            // SAFETY: best-effort cleanup of a temporary sibling in dir_fd.
            let _ = unsafe { libc::unlinkat(dir_fd, c_name.as_ptr(), 0) };
        }
    }

    pub(super) fn sync_dir_fd(dir_fd: RawFd) -> io::Result<()> {
        // SAFETY: fsync on a valid owned directory descriptor.
        if unsafe { libc::fsync(dir_fd) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(windows)]
mod windows {
    use super::{io, File, Path};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::{LocalFree, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SE_FILE_OBJECT,
            },
            EqualSid, GetAce, GetTokenInformation, IsValidAcl, IsValidSid, TokenUser,
            ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
            SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        },
        Storage::FileSystem::{
            CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, CREATE_NEW,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS, OPEN_EXISTING,
        },
        System::{
            SystemServices::ACCESS_ALLOWED_ACE_TYPE,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    struct Local(*mut std::ffi::c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            // SAFETY: these allocations come from LocalAlloc-based Windows APIs.
            unsafe {
                LocalFree(self.0);
            }
        }
    }

    pub(super) fn open(path: &Path, write: bool, exclusive: bool) -> io::Result<File> {
        let mut token = null_mut();
        // SAFETY: the current process handle is valid and token is writable.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcessToken returned a new owned handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut buffer = [0usize; 128];
        let mut len = 0;
        // SAFETY: buffer is aligned for TOKEN_USER and the supplied size is in bytes.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as u32,
                &mut len,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful query initialized an aligned TOKEN_USER in buffer.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 0,
        };
        let _security;
        if write {
            let mut text = null_mut();
            // SAFETY: the token buffer retains the SID and text is writable.
            if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let _text = Local(text.cast());
            let mut length = 0;
            // SAFETY: Windows returned a terminated UTF-16 SID.
            let user = unsafe {
                while *text.add(length) != 0 {
                    length += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
            };
            let sddl: Vec<u16> = format!("O:{user}D:P(A;;FA;;;{user})")
                .encode_utf16()
                .chain([0])
                .collect();
            // SAFETY: sddl is terminated and attributes retains the descriptor through creation.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    1,
                    &mut attributes.lpSecurityDescriptor,
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            _security = Local(attributes.lpSecurityDescriptor);
        }
        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let disposition = if exclusive {
            CREATE_NEW
        } else if write {
            OPEN_ALWAYS
        } else {
            OPEN_EXISTING
        };
        // SAFETY: name is terminated and security attributes remain live through the open.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                if write {
                    GENERIC_READ | GENERIC_WRITE
                } else {
                    GENERIC_READ
                },
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &attributes,
                disposition,
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned a fresh owned handle.
        let file = unsafe { File::from_raw_handle(handle) };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the descriptor stays open and the output buffer has the required type.
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.nNumberOfLinks != 1 || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("invalid settlement file links"));
        }
        let mut owner = null_mut();
        let mut acl: *mut ACL = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: file retains the handle and all requested output pointers are valid.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _descriptor = Local(descriptor);
        let mut ace = null_mut();
        // SAFETY: the retained descriptor owns the SID and ACL. Check the type and
        // minimum extent of the sole ACE before comparing its embedded SID.
        let private = unsafe {
            !owner.is_null()
                && EqualSid(owner, sid) != 0
                && !acl.is_null()
                && IsValidAcl(acl) != 0
                && (*acl).AceCount == 1
                && GetAce(acl, 0, &mut ace) != 0
                && !ace.is_null()
                && {
                    let header = &*ace.cast::<windows_sys::Win32::Security::ACE_HEADER>();
                    let offset = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
                    let size = usize::from(header.AceSize);
                    u32::from(header.AceType) == ACCESS_ALLOWED_ACE_TYPE && size >= offset + 8 && {
                        let allowed = ace.cast::<u8>().add(offset);
                        size >= offset + 8 + 4 * usize::from(*allowed.add(1))
                            && IsValidSid(allowed.cast()) != 0
                            && EqualSid(allowed.cast(), sid) != 0
                    }
                }
        };
        if !private {
            return Err(io::Error::other("expected owner-only settlement file"));
        }
        Ok(file)
    }
}

// Return oldest to newest by last complete line, including after compaction.
fn read_records(file: &mut File) -> io::Result<Vec<SettlementRecord>> {
    const MAX_BYTES: u64 = 32 * 1024 * 1024;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("oversized settlement ledger"));
    }
    let mut seen = HashSet::new();
    let mut records = Vec::new();
    for line in bytes.rsplit(|b| *b == b'\n').skip(1) {
        if line.is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_slice::<SettlementRecord>(line) {
            if record.v == 1 && seen.insert(record.id.clone()) {
                records.push(record);
            }
        }
    }
    records.reverse();
    Ok(records)
}

pub(crate) fn read_existing(tachi_home: &Path) -> io::Result<Vec<SettlementRecord>> {
    let dir = tachi_home.join("inference");
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let dir_fd = unix_dir::open_private_dir(&dir)?;
        let mut file = unix_dir::open_private_at(dir_fd.as_raw_fd(), FILE_NAME, false, false)?;
        read_records(&mut file)
    }
    #[cfg(not(unix))]
    {
        if !fs::symlink_metadata(&dir)?.is_dir() {
            return Err(io::Error::other("invalid inference directory"));
        }
        read_records(&mut open_private(&dir.join(FILE_NAME), false)?)
    }
}

pub(crate) fn load_deduplicated_settlements(
    tachi_home: &Path,
) -> Result<Vec<SettlementRecord>, String> {
    match read_existing(tachi_home) {
        Ok(records) => Ok(records),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("read inference settlements: {e}")),
    }
}

#[cfg(unix)]
fn append_in_dir_fd(dir_fd: std::os::fd::RawFd, record: &SettlementRecord) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let lock = unix_dir::open_private_at(dir_fd, ".settlements.lock", true, false)?;
    unix_dir::acquire_lock_bounded(&lock)?;

    let mut file = unix_dir::open_private_at(dir_fd, FILE_NAME, true, false)?;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    // A torn suffix must never become a complete record on the next append.
    let mut end = file.seek(SeekFrom::End(0))?;
    let mut chunk = [0; 4096];
    while end != 0 {
        let start = end.saturating_sub(chunk.len() as u64);
        let tail = &mut chunk[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(tail)?;
        if let Some(pos) = tail.iter().rposition(|b| *b == b'\n') {
            end = start + pos as u64 + 1;
            break;
        }
        end = start;
    }
    if end != file.metadata()?.len() {
        file.set_len(end)?;
    }
    file.seek(SeekFrom::End(0))?;
    file.write_all(&line)?;
    file.sync_all()?;
    if end == 0 {
        unix_dir::sync_dir_fd(dir_fd)?;
    }
    if file.metadata()?.len() > 4 * 1024 * 1024 {
        file.rewind()?;
        let records = read_records(&mut file)?;
        let mut compact = Vec::new();
        for record in &records[records.len().saturating_sub(5000)..] {
            serde_json::to_writer(&mut compact, record)?;
            compact.push(b'\n');
        }
        let tmp_name = format!(".{FILE_NAME}.tmp.{}", Uuid::new_v4());
        let mut sibling = unix_dir::open_private_at(dir_fd, &tmp_name, true, true)?;
        let write_result = sibling.write_all(&compact).and_then(|_| sibling.sync_all());
        drop(sibling);
        if let Err(err) = write_result
            .and_then(|_| unix_dir::rename_at(dir_fd, &tmp_name, FILE_NAME))
            .and_then(|_| unix_dir::sync_dir_fd(dir_fd))
        {
            unix_dir::unlink_at(dir_fd, &tmp_name);
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(all(unix, test))]
pub(crate) fn append(dir: &Path, record: &SettlementRecord) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let dir_fd = unix_dir::open_private_dir(dir)?;
    append_in_dir_fd(dir_fd.as_raw_fd(), record)
}

#[cfg(all(not(unix), test))]
pub(crate) fn append(dir: &Path, record: &SettlementRecord) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let lock = open_private(&dir.join(".settlements.lock"), true)?;
    lock.lock()?;

    let path = dir.join(FILE_NAME);
    let mut file = open_private(&path, true)?;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    let mut end = file.seek(SeekFrom::End(0))?;
    let mut chunk = [0; 4096];
    while end != 0 {
        let start = end.saturating_sub(chunk.len() as u64);
        let tail = &mut chunk[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(tail)?;
        if let Some(pos) = tail.iter().rposition(|b| *b == b'\n') {
            end = start + pos as u64 + 1;
            break;
        }
        end = start;
    }
    if end != file.metadata()?.len() {
        file.set_len(end)?;
    }
    file.seek(SeekFrom::End(0))?;
    file.write_all(&line)?;
    file.sync_all()?;
    if end == 0 {
        crate::utils::sync_parent_dir(&path).map_err(io::Error::other)?;
    }
    if file.metadata()?.len() > 4 * 1024 * 1024 {
        file.rewind()?;
        let records = read_records(&mut file)?;
        let mut compact = Vec::new();
        for record in &records[records.len().saturating_sub(5000)..] {
            serde_json::to_writer(&mut compact, record)?;
            compact.push(b'\n');
        }
        #[cfg(not(windows))]
        crate::utils::write_owner_only_file_atomic(&path, &compact).map_err(io::Error::other)?;
        #[cfg(windows)]
        {
            let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4()));
            let mut sibling = windows::open(&tmp, true, true)?;
            let result = sibling.write_all(&compact).and_then(|_| sibling.sync_all());
            drop(sibling);
            if let Err(e) = result.and_then(|_| fs::rename(&tmp, &path)) {
                let _ = fs::remove_file(tmp);
                return Err(e);
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) use live::SettlementLedger;

#[cfg(unix)]
mod live {
    use super::{append_in_dir_fd, io, unix_dir, SettlementRecord, Uuid};
    use std::collections::HashMap;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Index {
        last_sweep: u64,
        records: HashMap<String, Arc<SettlementRecord>>,
    }

    pub(crate) struct SettlementLedger {
        dir_fd: Arc<OwnedFd>,
        current: Mutex<Index>,
    }

    impl SettlementLedger {
        pub(crate) fn open(dir: &Path) -> io::Result<Self> {
            Ok(Self {
                dir_fd: Arc::new(unix_dir::open_private_dir(dir)?),
                current: Mutex::default(),
            })
        }

        pub(crate) fn get_current_epoch(
            &self,
            epoch: Uuid,
            id: &str,
        ) -> Option<Arc<SettlementRecord>> {
            self.current
                .lock()
                .unwrap()
                .records
                .get(id)
                .filter(|r| r.epoch == epoch)
                .cloned()
        }

        // Publish under the broker's entries lock before an eviction can race a retry.
        pub(crate) fn remember(&self, record: Arc<SettlementRecord>, tick: u64) {
            let mut index = self.current.lock().unwrap();
            if index.last_sweep != tick {
                index.records.retain(|_, r| r.expires_tick > tick);
                index.last_sweep = tick;
            }
            if record.expires_tick > tick {
                index.records.insert(record.id.clone(), record);
            }
        }

        pub(crate) async fn persist(&self, record: Arc<SettlementRecord>) {
            let dir_fd = self.dir_fd.clone();
            match tokio::task::spawn_blocking(move || append_in_dir_fd(dir_fd.as_raw_fd(), &record))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("[inference-broker] settlement write failed: {e}"),
                Err(_) => eprintln!("[inference-broker] settlement writer stopped"),
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn fixture_record() -> SettlementRecord {
    SettlementRecord {
        v: 1,
        id: "a".into(),
        epoch: Uuid::new_v4(),
        binding: Uuid::new_v4(),
        expires_tick: 300,
        call_digest_hex: "0".repeat(64),
        agent: "bot".into(),
        purpose: "chat".into(),
        alias: "openai.default".into(),
        model: "fixture".into(),
        conversation: Uuid::new_v4().to_string(),
        turn: Uuid::new_v4(),
        admitted_at: "2026-12-29T10:00:00Z".into(),
        settled_at: "2026-12-29T11:30:00Z".into(),
        receipt: serde_json::json!({"state":"completed","delivery":"pending"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn compaction_keeps_the_last_complete_version_and_discards_torn_suffix() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("inference");
        fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = dir.join(FILE_NAME);
        let file = open_private(&path, true).unwrap();
        let mut record = fixture_record();
        let mut file = std::io::BufWriter::new(file);
        file.write_all(&vec![b'x'; 4 * 1024 * 1024]).unwrap();
        file.write_all(b"\n").unwrap();
        for n in 0..=5000 {
            record.id = n.to_string();
            serde_json::to_writer(&mut file, &record).unwrap();
            file.write_all(b"\n").unwrap();
        }
        record.id = "torn".into();
        serde_json::to_writer(&mut file, &record).unwrap();
        file.flush().unwrap();
        drop(file);
        record.id = "1".into();
        record.receipt["delivery"] = "written".into();
        append(&dir, &record).unwrap();
        let records = read_existing(home.path()).unwrap();
        assert_eq!(records.len(), 5000);
        assert_eq!(records.first().unwrap().id, "2");
        assert_eq!(records.last().unwrap().id, "1");
        assert_eq!(records.last().unwrap().receipt["delivery"], "written");
        assert!(!records.iter().any(|r| r.id == "torn" || r.id == "0"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_linked_or_public_files_before_writing() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let target = tmp.path().join("other");
        open_private(&target, true)
            .unwrap()
            .write_all(b"unchanged")
            .unwrap();
        let lock = tmp.path().join(".settlements.lock");
        symlink(&target, &lock).unwrap();
        assert!(open_private(&lock, true).is_err());
        let ledger = tmp.path().join(FILE_NAME);
        fs::hard_link(&target, &ledger).unwrap();
        assert!(open_private(&ledger, true).is_err());
        assert!(open_private(&ledger, false).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"unchanged");
        let public = tmp.path().join("public");
        fs::write(&public, []).unwrap();
        fs::set_permissions(&public, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_private(&public, false).is_err());
    }
}
