//! Windows gateway NTFS authority, private execution markers and process-tree supervision.
use crate::managed_run_control::windows_status::{
    file_security, handle_path, open_relative, validate_regular, DirectoryAuthority,
    PrivateSecurity, UserSid,
};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::mem::{offset_of, size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Wdk::Storage::FileSystem::{FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF};
use windows_sys::Win32::Foundation::{
    GetLastError, LocalFree, SetHandleInformation, SetLastError, ERROR_ALREADY_EXISTS,
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, FILETIME, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Foundation::{GENERIC_EXECUTE, GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::{
    EqualSid, GetAce, IsValidSid, IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    ACCESS_ALLOWED_ACE, ACE_HEADER, PSID, SE_DACL_PROTECTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    OpenJobObjectW, QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::SystemServices::{
    ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, ACCESS_DENIED_OBJECT_ACE_TYPE,
    JOB_OBJECT_QUERY, JOB_OBJECT_TERMINATE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    GetProcessTimes, InitializeProcThreadAttributeList, OpenProcess, ResumeThread,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};

fn check_access(file: &File, private: bool) -> io::Result<()> {
    check_acl(file, private, private)
}

pub(super) fn check_acl(file: &File, private: bool, protected: bool) -> io::Result<()> {
    let user = UserSid::process().map_err(io::Error::other)?;
    let security = file_security(file).map_err(io::Error::other)?;
    let dacl = security.dacl;
    let denied = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe remote gateway owner or DACL",
        )
    };
    // Access must also have succeeded for this process. Elevated Windows
    // creators can receive a group owner instead of their individual SID.
    let trusted = |sid: PSID| {
        // SAFETY: callers validate the SID within the retained descriptor.
        unsafe {
            EqualSid(sid, user.pointer()) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
        }
    };
    if !trusted(security.owner) || (protected && security.control & SE_DACL_PROTECTED == 0) {
        return Err(denied());
    }
    let public_read = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | GENERIC_READ | GENERIC_EXECUTE;
    // SAFETY: the ACL was validated and remains live. Check each ACE layout
    // and the variable length SID against AceSize before passing it to Win32.
    unsafe {
        for index in 0..u32::from((*dacl).AceCount) {
            let mut ace = null_mut();
            if GetAce(dacl, index, &mut ace) == 0 || ace.is_null() {
                return Err(denied());
            }
            let header = &*ace.cast::<ACE_HEADER>();
            match u32::from(header.AceType) {
                ACCESS_DENIED_ACE_TYPE | ACCESS_DENIED_OBJECT_ACE_TYPE => continue,
                ACCESS_ALLOWED_ACE_TYPE => {}
                // Object-specific, conditional and unknown grants have other
                // layouts. Never interpret these as ordinary read-only ACEs.
                _ => return Err(denied()),
            }
            let offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
            let size = usize::from(header.AceSize);
            if size < offset + 8 {
                return Err(denied());
            }
            let sid = ace.cast::<u8>().add(offset);
            let sid_size = 8 + 4 * usize::from(*sid.add(1));
            if offset + sid_size > size || IsValidSid(sid.cast()) == 0 {
                return Err(denied());
            }
            let mask = (*ace.cast::<ACCESS_ALLOWED_ACE>()).Mask;
            let allowed = if private { 0 } else { public_read };
            if mask & !allowed != 0 && !trusted(sid.cast()) {
                return Err(denied());
            }
        }
    }
    Ok(())
}

fn directory(path: &Path, access: u32) -> io::Result<DirectoryAuthority> {
    DirectoryAuthority::open(path, access).map_err(|e| io::Error::other(e.to_string()))
}

pub(super) fn marker_ids(path: &Path) -> Result<std::collections::BTreeSet<String>, String> {
    use crate::managed_run_control::windows_status::AnchoredRunStatusOpenError;
    let anchor = match DirectoryAuthority::open(path, READ_CONTROL) {
        Ok(anchor) => anchor,
        Err(AnchoredRunStatusOpenError::Absent) => return Ok(Default::default()),
        Err(e) => return Err(format!("cannot inspect remote execution markers: {e}")),
    };
    let mut ids = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(handle_path(anchor.directory())?).map_err(|e| e.to_string())? {
        check_access(anchor.directory(), true).map_err(|e| e.to_string())?;
        let name = entry
            .map_err(|e| e.to_string())?
            .file_name()
            .into_string()
            .map_err(|_| "invalid marker filename")?;
        // A crash before atomic publication leaves the previous marker authoritative.
        if name
            .strip_prefix(".tmp-")
            .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok())
        {
            continue;
        }
        let id = name
            .strip_suffix(".json")
            .ok_or("unexpected entry in remote execution markers")?;
        valid_run_id(id)?;
        ids.insert(id.to_owned());
    }
    Ok(ids)
}

fn valid_run_id(id: &str) -> Result<(), String> {
    if !id
        .strip_prefix("rrun-")
        .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s))
    {
        return Err("invalid remote run identity".into());
    }
    Ok(())
}

pub(super) fn write_marker(home: &Path, id: &str, bytes: &[u8]) -> Result<(), String> {
    use crate::managed_run_control::windows_status::validate_directory;
    use std::io::Write;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_WRITE_THROUGH,
    };
    valid_run_id(id)?;
    let parent = directory(home, 0).map_err(|e| e.to_string())?;
    let security = PrivateSecurity::for_user(&UserSid::process()?)?;
    let dir = open_relative(
        parent.directory(),
        "run-pgids".as_ref(),
        READ_CONTROL,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_OPEN_IF,
        FILE_DIRECTORY_FILE,
        Some(&security),
    )
    .map_err(|e| e.to_string())?;
    validate_directory(&dir).map_err(|e| e.to_string())?;
    check_access(&dir, true).map_err(|e| e.to_string())?;
    let path = handle_path(&dir)?;
    let temp = format!(".tmp-{}", uuid::Uuid::new_v4());
    let mut file = open_relative(
        &dir,
        temp.as_ref(),
        GENERIC_WRITE | READ_CONTROL,
        FILE_SHARE_READ,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE | FILE_WRITE_THROUGH,
        Some(&security),
    )
    .map_err(|e| e.to_string())?;
    let result = (|| {
        regular(&file)?;
        check_access(&file, true)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(path.join(&temp), path.join(format!("{id}.json")))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(path.join(temp));
    }
    result.map_err(|e| e.to_string())
}

pub(super) fn read_marker(path: &Path) -> Result<Vec<u8>, String> {
    let file = operator(path, true).map_err(|e| e.to_string())?;
    super::config::read_bounded(file.file).map_err(|e| e.to_string())
}

pub(super) fn fold(path: &Path) -> PathBuf {
    let path = path.to_string_lossy();
    PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(&path).to_lowercase())
}

pub(super) fn validate_recovery_run_root(
    config: &super::config::GatewayConfig,
    id: &str,
    root: &Path,
) -> Result<DirectoryAuthority, String> {
    use crate::managed_run_control::windows_status::AnchoredRunStatusOpenError;
    valid_run_id(id)?;
    let invalid = || format!("invalid recovery run_root for {id}");
    if !root.is_absolute()
        || root.file_name() != Some(OsStr::new(id))
        || root
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(invalid());
    }
    let parent = root.parent().ok_or_else(invalid)?;
    let anchor = directory(parent, 0).map_err(|_| invalid())?;
    let canonical = handle_path(anchor.directory())?.join(id);
    let target = fold(&canonical);
    if fold(root) != target
        || config
            .canonical_worker_runs_dir
            .as_ref()
            .is_some_and(|runs| fold(&runs.join(id)) != target)
    {
        return Err(invalid());
    }
    let overlaps = |path: &Path| {
        let other = fold(path);
        !other.as_os_str().is_empty() && (other.starts_with(&target) || target.starts_with(other))
    };
    if overlaps(&config.canonical_home)
        || overlaps(&config.canonical_config_path)
        || overlaps(&config.canonical_private_key)
        || config.canonical_origin_db.as_deref().is_some_and(overlaps)
        || config
            .destinations
            .iter()
            .any(|dest| overlaps(&dest.canonical_repo_root) || overlaps(&dest.canonical_git_dir))
        || config
            .workspaces
            .iter()
            .any(|workspace| overlaps(&workspace.canonical_root))
    {
        return Err(invalid());
    }
    // Neither the root nor the path passed to git worktree remove may redirect.
    for path in [root.to_owned(), root.join("worktree")] {
        match DirectoryAuthority::open(&path, 0) {
            Ok(dir) if fold(&handle_path(dir.directory())?) == fold(&path) => {}
            Err(AnchoredRunStatusOpenError::Absent) => break,
            _ => return Err(invalid()),
        }
    }
    Ok(anchor)
}

pub(super) fn home(path: &Path) -> io::Result<DirectoryAuthority> {
    let anchor = directory(path, READ_CONTROL)?;
    check_access(anchor.directory(), true)?;
    Ok(anchor)
}

#[derive(Debug)]
pub(super) struct PinnedFile {
    pub file: File,
    _parent: DirectoryAuthority,
}

impl PinnedFile {
    pub fn path(&self) -> io::Result<PathBuf> {
        handle_path(&self.file).map_err(io::Error::other)
    }
}

pub(super) fn regular(file: &File) -> io::Result<()> {
    if validate_regular(file)
        .map_err(io::Error::other)?
        .nNumberOfLinks
        != 1
    {
        return Err(io::Error::other("remote gateway refuses hard links"));
    }
    Ok(())
}

// A profile normally inherits its private user ACL. Do not launch a worker
// if a provider store instead grants access to one of its broad restricting SIDs.
pub(super) fn check_provider_store(path: &Path, names: &[&str]) -> io::Result<()> {
    use crate::managed_run_control::windows_status::AnchoredRunStatusOpenError;
    let parent = match DirectoryAuthority::open(path, 0) {
        Ok(parent) => parent,
        Err(AnchoredRunStatusOpenError::Absent) => return Ok(()),
        Err(e) => return Err(io::Error::other(e.to_string())),
    };
    for &name in names {
        let file = match open_relative(
            parent.directory(),
            name.as_ref(),
            READ_CONTROL,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
            None,
        ) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        regular(&file)?;
        check_acl(&file, true, false)?;
    }
    Ok(())
}

pub(super) fn operator(path: &Path, private: bool) -> io::Result<PinnedFile> {
    open(path, private, false, false)
}

pub(super) fn open_state_file(path: &Path, create: bool) -> io::Result<PinnedFile> {
    open(path, true, true, create)
}

fn open(path: &Path, private: bool, writable: bool, create: bool) -> io::Result<PinnedFile> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing gateway file name"))?;
    let parent_path = path
        .parent()
        .ok_or_else(|| io::Error::other("missing gateway directory"))?;
    let parent = if create {
        home(parent_path)?
    } else {
        directory(parent_path, 0)?
    };
    let security = if create {
        let user = UserSid::process().map_err(io::Error::other)?;
        Some(PrivateSecurity::for_user(&user).map_err(io::Error::other)?)
    } else {
        None
    };
    let file = open_relative(
        parent.directory(),
        name,
        GENERIC_READ | if writable { GENERIC_WRITE } else { 0 },
        FILE_SHARE_READ | if writable { FILE_SHARE_WRITE } else { 0 },
        if create { FILE_OPEN_IF } else { FILE_OPEN },
        FILE_NON_DIRECTORY_FILE,
        security.as_ref(),
    )?;
    regular(&file)?;
    check_access(&file, private)?;
    Ok(PinnedFile {
        file,
        _parent: parent,
    })
}

// Git for Windows expects drive paths. Normalize the spelling only after
// obtaining the local DOS name from the validated NTFS handle.
pub(super) fn git_path(file: &File) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = handle_path(file)?;
    let dos = path
        .to_str()
        .and_then(|p| p.strip_prefix(r"\\?\"))
        .ok_or("invalid local Git path")?;
    if dos.split('\\').any(|name| name.ends_with(['.', ' '])) {
        return Err("ambiguous Windows drive path".into());
    }
    Ok(PathBuf::from(dos))
}

pub(super) fn checked_dir_path(path: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    git_path(directory(path, 0)?.directory())
}

pub(super) fn resolve_pinned_git_dir(
    repo: &Path,
) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let root = directory(repo, 0)?;
    let canonical = git_path(root.directory())?;
    let entry = open_relative(
        root.directory(),
        ".git".as_ref(),
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        FILE_OPEN,
        0,
        None,
    )?;
    if entry.metadata()?.is_dir() {
        crate::managed_run_control::windows_status::validate_directory(&entry)
            .map_err(|err| err.to_string())?;
        return Ok((canonical, git_path(&entry)?));
    }
    regular(&entry)?;
    let raw = super::config::read_bounded(entry)?;
    let spec = Path::new(super::config::gitdir_spec(std::str::from_utf8(&raw)?)?);
    if !spec.is_absolute()
        && (spec.has_root()
            || matches!(
                spec.components().next(),
                Some(std::path::Component::Prefix(_))
            ))
    {
        return Err("ambiguous Windows gitdir path".into());
    }
    let git = directory(&canonical.join(spec), 0)?;
    Ok((canonical, git_path(git.directory())?))
}

const POLL: Duration = Duration::from_millis(10);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = value.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::other("embedded NUL in Windows process input"));
    }
    units.push(0);
    Ok(units)
}

fn checked(result: i32) -> io::Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn creation_time(process: &OwnedHandle) -> io::Result<u64> {
    let mut created = FILETIME::default();
    // SAFETY: the process handle is retained and all four outputs are writable.
    unsafe {
        checked(GetProcessTimes(
            process.as_raw_handle(),
            &mut created,
            &mut FILETIME::default(),
            &mut FILETIME::default(),
            &mut FILETIME::default(),
        ))?;
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

fn exited(process: &OwnedHandle) -> io::Result<bool> {
    // SAFETY: process is open for synchronization throughout the wait.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

fn open_process(pid: u32) -> io::Result<Option<OwnedHandle>> {
    // SAFETY: OpenProcess takes scalar arguments and returns a fresh handle or NULL.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // SAFETY: non-null handle newly owned by this call.
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(raw) }))
}

pub(super) fn protect_gateway_process() -> io::Result<()> {
    use windows_sys::Win32::Security::{SetKernelObjectSecurity, DACL_SECURITY_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let security = private_security("GA")?;
    // SAFETY: only change this dedicated gateway's process DACL. A launcher
    // may have granted access to the logon SID in its default descriptor.
    unsafe {
        checked(SetKernelObjectSecurity(
            GetCurrentProcess(),
            DACL_SECURITY_INFORMATION,
            security.attributes().lpSecurityDescriptor,
        ))
    }
}

fn private_security(rights: &str) -> io::Result<PrivateSecurity> {
    let sid = UserSid::process()
        .and_then(|s| s.text())
        .map_err(io::Error::other)?;
    PrivateSecurity::from_sddl(&format!("O:{sid}D:P(A;;{rights};;;{sid})"))
        .map_err(io::Error::other)
}

// The key goes away with the user hive. Never mint a replacement value in an
// existing key: a partial initialization must not authorize stale-job cleanup.
pub(super) fn boot_id() -> io::Result<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, HKEY_CURRENT_USER,
        KEY_QUERY_VALUE, KEY_SET_VALUE, REG_BINARY, REG_CREATED_NEW_KEY, REG_OPTION_VOLATILE,
    };
    static INIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = INIT.lock().unwrap_or_else(|e| e.into_inner());
    let security = private_security("KA")?;
    let path = wide(r"Volatile Environment\TachiRemoteBootV1".as_ref())?;
    let (mut key, mut disposition) = (null_mut(), 0);
    let mut data = [0u8; 16];
    let mut length = data.len() as u32;
    let mut kind = REG_BINARY;
    // SAFETY: the descriptor and path live through creation, the binary value
    // fits the buffer, and the only owned key is closed on both paths.
    unsafe {
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            path.as_ptr(),
            0,
            null(),
            REG_OPTION_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            &security.attributes(),
            &mut key,
            &mut disposition,
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let status = if disposition == REG_CREATED_NEW_KEY {
            data = *uuid::Uuid::new_v4().as_bytes();
            RegSetValueExW(key, null(), 0, REG_BINARY, data.as_ptr(), length)
        } else {
            RegQueryValueExW(
                key,
                null(),
                null(),
                &mut kind,
                data.as_mut_ptr(),
                &mut length,
            )
        };
        RegCloseKey(key);
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
    }
    if kind != REG_BINARY || length != 16 || data == [0; 16] {
        return Err(io::Error::other("invalid Windows remote boot epoch"));
    }
    Ok(uuid::Uuid::from_bytes(data).to_string())
}

struct LocalSid(PSID);

impl LocalSid {
    fn parse(text: &str) -> io::Result<Self> {
        let text = wide(text.as_ref())?;
        let mut sid = null_mut();
        // SAFETY: the input is terminated and the output allocation is owned.
        unsafe { checked(ConvertStringSidToSidW(text.as_ptr(), &mut sid))? };
        Ok(Self(sid))
    }
}

impl Drop for LocalSid {
    fn drop(&mut self) {
        // SAFETY: ConvertStringSidToSidW returned this allocation.
        unsafe { LocalFree(self.0) };
    }
}

fn restricted_token(run: &str, security: &PrivateSecurity) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, GetSecurityDescriptorDacl, GetTokenInformation, IsValidAcl,
        SetTokenInformation, TokenDefaultDacl, TokenGroups, DISABLE_MAX_PRIVILEGE,
        SID_AND_ATTRIBUTES, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL,
        TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::SystemServices::SE_GROUP_LOGON_ID;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let sids = [
        LocalSid::parse(run)?,
        LocalSid::parse("S-1-1-0")?,
        LocalSid::parse("S-1-5-32-545")?,
    ];
    let entry = |sid| SID_AND_ATTRIBUTES {
        Sid: sid,
        Attributes: 0,
    };
    let mut allow: Vec<_> = sids.iter().map(|s| entry(s.0)).collect();
    let mut disable = Vec::new();
    let mut token = null_mut();
    // SAFETY: the process pseudo-handle is valid. The aligned variable length
    // TokenGroups buffer, security descriptor DACL, and all pointed-to SIDs
    // outlive CreateRestrictedToken and SetTokenInformation.
    unsafe {
        checked(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
            &mut token,
        ))?;
        let source = OwnedHandle::from_raw_handle(token);
        let mut bytes = 0;
        GetTokenInformation(
            source.as_raw_handle(),
            TokenGroups,
            null_mut(),
            0,
            &mut bytes,
        );
        if (bytes as usize) < size_of::<TOKEN_GROUPS>() {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        let groups = storage.as_mut_ptr().cast::<TOKEN_GROUPS>();
        checked(GetTokenInformation(
            source.as_raw_handle(),
            TokenGroups,
            groups.cast(),
            bytes,
            &mut bytes,
        ))?;
        let count = (*groups).GroupCount as usize;
        if count
            > (size_of_val(storage.as_slice()) - offset_of!(TOKEN_GROUPS, Groups))
                / size_of::<SID_AND_ATTRIBUTES>()
        {
            return Err(io::Error::other("invalid token group count"));
        }
        for group in std::slice::from_raw_parts(
            (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>(),
            count,
        ) {
            if IsWellKnownSid(group.Sid, WinBuiltinAdministratorsSid) != 0 {
                disable.push(entry(group.Sid));
            } else if group.Attributes & SE_GROUP_LOGON_ID as u32 == SE_GROUP_LOGON_ID as u32 {
                allow.push(entry(group.Sid));
            }
        }
        let mut restricted = null_mut();
        checked(CreateRestrictedToken(
            source.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE,
            disable.len() as u32,
            disable.as_ptr(),
            0,
            null(),
            allow.len() as u32,
            allow.as_ptr(),
            &mut restricted,
        ))?;
        let restricted = OwnedHandle::from_raw_handle(restricted);
        let (mut present, mut dacl, mut defaulted) = (0, null_mut(), 0);
        checked(GetSecurityDescriptorDacl(
            security.attributes().lpSecurityDescriptor,
            &mut present,
            &mut dacl,
            &mut defaulted,
        ))?;
        if present == 0 || dacl.is_null() || IsValidAcl(dacl) == 0 {
            return Err(io::Error::other("missing restricted worker default DACL"));
        }
        let default_dacl = TOKEN_DEFAULT_DACL { DefaultDacl: dacl };
        checked(SetTokenInformation(
            restricted.as_raw_handle(),
            TokenDefaultDacl,
            (&raw const default_dacl).cast(),
            size_of::<TOKEN_DEFAULT_DACL>() as u32,
        ))?;
        Ok(restricted)
    }
}

pub(super) struct Worker {
    token: OwnedHandle,
    sddl: String,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Worker>();
    assert_send_sync::<Job>();
    assert_send_sync::<JobChild>();
};

impl Worker {
    // Install inheritable grants at creation, before Git or the credential
    // writer populates the tree. Never propagate ACLs down a checkout by name.
    pub(super) fn prepare(root: &Path, writable_worktree: bool) -> io::Result<Self> {
        use crate::managed_run_control::windows_status::validate_directory;
        use windows_sys::Wdk::Storage::FileSystem::{FILE_CREATE, FILE_DIRECTORY_FILE};
        let random = uuid::Uuid::new_v4().as_u128();
        let sid = format!(
            "S-1-9-{}-{}-{}-{}",
            random as u32,
            (random >> 32) as u32,
            (random >> 64) as u32,
            (random >> 96) as u32
        );
        let user = UserSid::process()
            .and_then(|s| s.text())
            .map_err(io::Error::other)?;
        // Grant generic access on worker kernel objects (processes, threads,
        // unnamed pipes) only to the gateway user, SYSTEM, and this run's SID,
        // excluding the shared logon SID so concurrent workers stay isolated.
        let sddl = format!("O:{user}D:P(A;;GA;;;{user})(A;;GA;;;SY)(A;;GA;;;{sid})");
        let kernel_security = PrivateSecurity::from_sddl(&sddl).map_err(io::Error::other)?;
        let token = restricted_token(&sid, &kernel_security)?;
        let create = |parent: &File, name: &OsStr, grant: &str| {
            // OWNER RIGHTS suppresses implicit owner WRITE_DAC on RX objects.
            let security = PrivateSecurity::from_sddl(&format!(
                "O:{user}D:P(A;OICI;FA;;;{user})(A;OICI;RC;;;OW){grant}"
            ))
            .map_err(io::Error::other)?;
            let file = open_relative(
                parent,
                name,
                READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                FILE_CREATE,
                FILE_DIRECTORY_FILE,
                Some(&security),
            )?;
            validate_directory(&file).map_err(|e| io::Error::other(e.to_string()))?;
            Ok::<_, io::Error>(file)
        };
        let parent = home(
            root.parent()
                .ok_or_else(|| io::Error::other("missing worker root"))?,
        )?;
        let run = create(
            parent.directory(),
            root.file_name()
                .ok_or_else(|| io::Error::other("missing run ID"))?,
            "",
        )?;
        create(&run, "runtime".as_ref(), &format!("(A;OICI;FA;;;{sid})"))?;
        let access = if writable_worktree { "FA" } else { "FRFX" };
        create(
            &run,
            "worktree".as_ref(),
            &format!("(A;OICI;{access};;;{sid})"),
        )?;
        create(
            &run,
            "verified-bin".as_ref(),
            &format!("(A;OICI;FRFX;;;{sid})"),
        )?;
        Ok(Self { token, sddl })
    }
}

pub(super) enum Launch<'a> {
    Preparation,
    Verify(&'a Worker),
    Review(&'a Worker),
}

// All gateway Command spawns acquire this lock too. On any early return the
// inheritable pipe ends must be dropped before releasing it.
pub(super) static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) struct Job(OwnedHandle);

impl Job {
    pub(super) fn create(run_id: &str) -> io::Result<(Self, String)> {
        let name = format!(
            r"Local\TachiRemoteRun-{run_id}-{}",
            uuid::Uuid::new_v4().simple()
        );
        let encoded = wide(name.as_ref())?;
        let security = private_security("GA")?;
        // SAFETY: the name and descriptor are retained through job creation.
        let (raw, error) = unsafe {
            SetLastError(0);
            let raw = CreateJobObjectW(&security.attributes(), encoded.as_ptr());
            (raw, GetLastError())
        };
        if raw.is_null() {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        // SAFETY: even on name collision the returned handle belongs to us.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(raw) });
        if error == ERROR_ALREADY_EXISTS {
            return Err(io::Error::other("remote job name collision"));
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: limits matches the information class and remains live for the call.
        unsafe {
            checked(SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            ))?;
        }
        Ok((job, name))
    }

    fn active(&self) -> io::Result<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the output matches the class and length and the handle is live.
        unsafe {
            checked(QueryInformationJobObject(
                self.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            ))?;
        }
        Ok(info.ActiveProcesses)
    }

    fn assigned_processes(&self) -> io::Result<Vec<OwnedHandle>> {
        use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
        use windows_sys::Win32::System::JobObjects::{
            JobObjectBasicProcessIdList, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        };
        let mut cap = 16usize;
        loop {
            let bytes = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList)
                + cap * size_of::<usize>();
            let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
            let list = storage
                .as_mut_ptr()
                .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            // SAFETY: pointer-aligned buffer is sized for `cap` ULONG_PTR process IDs.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    list.cast(),
                    (storage.len() * size_of::<usize>()) as u32,
                    null_mut(),
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_MORE_DATA as i32) && cap < 4096 {
                    cap *= 2;
                    continue;
                }
                return Err(err);
            }
            // SAFETY: QueryInformationJobObject initialized the header and `count` entries.
            let count = unsafe { (*list).NumberOfProcessIdsInList as usize }.min(cap);
            let ids = unsafe {
                std::slice::from_raw_parts(
                    (&raw const (*list).ProcessIdList).cast::<usize>(),
                    count,
                )
            };
            let mut handles = Vec::with_capacity(count);
            for &pid in ids {
                if let Ok(Some(handle)) = open_process(pid as u32) {
                    handles.push(handle);
                }
            }
            return Ok(handles);
        }
    }

    fn terminate(&self) -> io::Result<()> {
        // SAFETY: this retained job handle has termination rights.
        unsafe { checked(TerminateJobObject(self.0.as_raw_handle(), 1)) }
    }

    pub(super) fn spawn_suspended(
        self,
        cmd: &std::process::Command,
        launch: Launch<'_>,
    ) -> io::Result<JobChild> {
        let (application, mut line) = command_line(cmd)?;
        let cwd = cmd
            .get_current_dir()
            .map(|dir| wide(dir.as_os_str()))
            .transpose()?;
        // Supply standard read-only Windows OS runtime paths alongside the
        // explicitly configured worker environment; never inherit user profile
        // or credential variables from the gateway process.
        let sys_root = PathBuf::from(
            std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("missing SystemRoot"))?,
        );
        let mut vars = std::collections::BTreeMap::new();
        vars.insert("SYSTEMROOT".to_owned(), sys_root.as_os_str().to_owned());
        vars.insert("WINDIR".to_owned(), sys_root.as_os_str().to_owned());
        vars.insert(
            "COMSPEC".to_owned(),
            sys_root.join(r"System32\cmd.exe").into_os_string(),
        );
        vars.insert(
            "PSMODULEPATH".to_owned(),
            sys_root
                .join(r"System32\WindowsPowerShell\v1.0\Modules")
                .into_os_string(),
        );
        vars.insert(
            "PATHEXT".to_owned(),
            std::ffi::OsString::from(".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC"),
        );
        if let Some(std::path::Component::Prefix(prefix)) = sys_root.components().next() {
            vars.insert("SYSTEMDRIVE".to_owned(), prefix.as_os_str().to_owned());
        }
        for sys_var in [
            "ProgramFiles",
            "ProgramFiles(x86)",
            "CommonProgramFiles",
            "CommonProgramFiles(x86)",
            "ProgramData",
            "PROCESSOR_ARCHITECTURE",
            "NUMBER_OF_PROCESSORS",
        ] {
            if let Some(val) = std::env::var_os(sys_var) {
                vars.insert(sys_var.to_ascii_uppercase(), val);
            }
        }
        for (key, value) in cmd.get_envs() {
            if let Some(value) = value {
                let key = key
                    .to_str()
                    .filter(|s| s.is_ascii() && !s.contains('='))
                    .ok_or_else(|| io::Error::other("invalid environment key"))?;
                vars.insert(key.to_ascii_uppercase(), value.to_owned());
            }
        }
        let mut env = Vec::new();
        for (key, value) in vars {
            let mut entry = std::ffi::OsString::from(key);
            entry.push("=");
            entry.push(value);
            env.extend(wide(&entry)?);
        }
        env.push(0);

        let guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (stdin, input) = pipe()?;
        let (stdout, output) = pipe()?;
        let (stderr, error) = pipe()?;

        let handles = [
            stdin.as_raw_handle(),
            output.as_raw_handle(),
            error.as_raw_handle(),
        ];
        let jobs = [self.0.as_raw_handle()];
        let mut bytes = 0;
        // SAFETY: size probe followed by pointer-aligned storage retained until
        // DeleteProcThreadAttributeList. Both handle arrays outlive the list.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes);
        }
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        // SAFETY: all handles are live. Only child pipe ends are inheritable.
        unsafe {
            for handle in handles {
                checked(SetHandleInformation(
                    handle,
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                ))?;
            }
            checked(InitializeProcThreadAttributeList(list, 2, 0, &mut bytes))?;
        }
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: all buffers, lists, strings and handles remain live until the
        // synchronous creation returns. StartupInfo is the first field of EXW.
        let result = unsafe {
            let result = (|| {
                for (kind, values) in [
                    (PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs.as_slice()),
                    (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles.as_slice()),
                ] {
                    checked(UpdateProcThreadAttribute(
                        list,
                        0,
                        kind as usize,
                        values.as_ptr().cast(),
                        size_of_val(values),
                        null_mut(),
                        null(),
                    ))?;
                }
                let startup = STARTUPINFOEXW {
                    StartupInfo: STARTUPINFOW {
                        cb: size_of::<STARTUPINFOEXW>() as u32,
                        dwFlags: STARTF_USESTDHANDLES,
                        hStdInput: handles[0],
                        hStdOutput: handles[1],
                        hStdError: handles[2],
                        ..Default::default()
                    },
                    lpAttributeList: list,
                };
                let flags = EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_UNICODE_ENVIRONMENT
                    | CREATE_NO_WINDOW
                    | CREATE_SUSPENDED;
                let dir = cwd.as_ref().map_or(null(), |p| p.as_ptr());
                let startup = (&raw const startup).cast();
                let process_security = match launch {
                    Launch::Preparation => {
                        let user = UserSid::process()
                            .and_then(|s| s.text())
                            .map_err(io::Error::other)?;
                        PrivateSecurity::from_sddl(&format!(
                            "O:{user}D:P(A;;GA;;;{user})(A;;GA;;;SY)"
                        ))
                        .map_err(io::Error::other)?
                    }
                    Launch::Verify(worker) | Launch::Review(worker) => {
                        PrivateSecurity::from_sddl(&worker.sddl).map_err(io::Error::other)?
                    }
                };
                let attributes = process_security.attributes();
                checked(match launch {
                    Launch::Preparation => CreateProcessW(
                        application.as_ptr(),
                        line.as_mut_ptr(),
                        &attributes,
                        &attributes,
                        1,
                        flags,
                        env.as_ptr().cast(),
                        dir,
                        startup,
                        &mut info,
                    ),
                    Launch::Verify(worker) | Launch::Review(worker) => CreateProcessAsUserW(
                        worker.token.as_raw_handle(),
                        application.as_ptr(),
                        line.as_mut_ptr(),
                        &attributes,
                        &attributes,
                        1,
                        flags,
                        env.as_ptr().cast(),
                        dir,
                        startup,
                        &mut info,
                    ),
                })
            })();
            DeleteProcThreadAttributeList(list);
            result
        };
        drop((stdin, output, error));
        drop(guard);
        result?;
        // SAFETY: successful creation transfers both handles to this supervisor.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(info.hProcess),
                OwnedHandle::from_raw_handle(info.hThread),
            )
        };
        let (native, stdout) = if matches!(launch, Launch::Review(_)) {
            (
                Some((
                    tokio::fs::File::from_std(input),
                    tokio::fs::File::from_std(stdout),
                )),
                None,
            )
        } else {
            drop(input);
            (None, Some(capture(stdout)))
        };
        Ok(JobChild {
            job: self,
            process,
            thread,
            pid: info.dwProcessId,
            native,
            stdout,
            _stderr: capture(stderr),
        })
    }
}

fn command_line(cmd: &std::process::Command) -> io::Result<(Vec<u16>, Vec<u16>)> {
    let name = Path::new(cmd.get_program());
    let program = if name.is_absolute() {
        name.to_owned()
    } else if name.file_name() == Some(name.as_os_str()) {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name).with_extension("exe"))
            .find(|exe| exe.is_file())
            .ok_or_else(|| io::Error::other("Windows executable unavailable"))?
    } else {
        return Err(io::Error::other("ambiguous Windows executable"));
    };
    let system = PathBuf::from(
        std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("missing SystemRoot"))?,
    )
    .join("System32");
    let ext = program
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut line = Vec::new();
    let application = match ext.as_str() {
        "cmd" | "bat" => {
            let shell = system.join("cmd.exe");
            append_arg(&mut line, shell.as_os_str())?;
            line.extend(" /d /v:off /s /c \"".encode_utf16());
            for (index, arg) in std::iter::once(program.as_os_str())
                .chain(cmd.get_args())
                .enumerate()
            {
                let arg = arg
                    .to_str()
                    .filter(|arg| !arg.contains(['"', '%', '\r', '\n', '\0']))
                    .ok_or_else(|| io::Error::other("unsafe Windows batch argument"))?;
                if index > 0 {
                    line.push(32);
                }
                line.push(34);
                line.extend(arg.encode_utf16());
                line.push(34);
            }
            line.push(34);
            shell
        }
        "exe" | "ps1" => {
            let app = if ext == "ps1" {
                let shell = system.join(r"WindowsPowerShell\v1.0\powershell.exe");
                append_arg(&mut line, shell.as_os_str())?;
                line.extend(" -NoLogo -NoProfile -NonInteractive -File ".encode_utf16());
                shell
            } else {
                program.clone()
            };
            append_arg(&mut line, program.as_os_str())?;
            for arg in cmd.get_args() {
                line.push(32);
                append_arg(&mut line, arg)?;
            }
            app
        }
        _ => return Err(io::Error::other("unsupported Windows executable")),
    };
    line.push(0);
    Ok((wide(application.as_os_str())?, line))
}

// Quote arguments according to Windows CRT rules, doubling trailing slashes
// before the closing quote and escaping literal quotes.
fn append_arg(line: &mut Vec<u16>, arg: &OsStr) -> io::Result<()> {
    let mut units = wide(arg)?;
    units.pop();
    if !units.is_empty() && !units.iter().any(|unit| matches!(unit, 9 | 32 | 34)) {
        line.extend(units);
        return Ok(());
    }
    line.push(34);
    let mut slashes = 0;
    for unit in units {
        if unit == 92 {
            slashes += 1;
            continue;
        }
        let count = if unit == 34 { slashes * 2 + 1 } else { slashes };
        line.extend(std::iter::repeat_n(92, count));
        line.push(unit);
        slashes = 0;
    }
    line.extend(std::iter::repeat_n(92, slashes * 2));
    line.push(34);
    Ok(())
}

fn pipe() -> io::Result<(File, File)> {
    let (mut read, mut write) = (null_mut(), null_mut());
    // SAFETY: on success both outputs are newly owned non-inheritable pipe ends.
    unsafe {
        checked(CreatePipe(&mut read, &mut write, null(), 0))?;
        Ok((File::from_raw_handle(read), File::from_raw_handle(write)))
    }
}

fn capture(mut file: File) -> tokio::task::JoinHandle<io::Result<Vec<u8>>> {
    tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        // Retain one overflow byte for the receipt validator, then drain to EOF
        // so a verbose child cannot stall on either pipe.
        let bound = super::executor::MAX_ADAPTER_OUTPUT_BYTES + 1;
        let mut chunk = [0; 8192];
        loop {
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&chunk[..n.min(bound - bytes.len())]),
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(bytes)
    })
}

pub(crate) struct JobChild {
    job: Job,
    process: OwnedHandle,
    thread: OwnedHandle,
    pub pid: u32,
    pub native: Option<(tokio::fs::File, tokio::fs::File)>,
    pub stdout: Option<tokio::task::JoinHandle<io::Result<Vec<u8>>>>,
    pub(super) _stderr: tokio::task::JoinHandle<io::Result<Vec<u8>>>,
}

impl JobChild {
    pub(super) fn creation_time(&self) -> io::Result<u64> {
        creation_time(&self.process)
    }

    pub(super) fn resume(&self) -> io::Result<()> {
        // SAFETY: the initial thread was created suspended and remains owned.
        if unsafe { ResumeThread(self.thread.as_raw_handle()) } != 1 {
            return Err(io::Error::other("unexpected initial thread suspend count"));
        }
        Ok(())
    }

    pub(super) async fn wait(&self) -> io::Result<std::process::ExitStatus> {
        while !exited(&self.process)? {
            tokio::time::sleep(POLL).await;
        }
        let mut code = 0;
        // SAFETY: process is signaled and retained and code is writable.
        unsafe { checked(GetExitCodeProcess(self.process.as_raw_handle(), &mut code))? };
        Ok(std::process::ExitStatus::from_raw(code))
    }

    pub(crate) async fn reap(&self) -> io::Result<()> {
        // Snapshot live member handles before termination: Windows decrements
        // ActiveProcesses during PspExitThread before signaling each EPROCESS.
        let mut processes = self.job.assigned_processes()?;
        self.job.terminate()?;
        let end = Instant::now() + DRAIN_TIMEOUT;
        loop {
            processes.extend(self.job.assigned_processes()?);
            let mut drained = self.job.active()? == 0 && exited(&self.process)?;
            for process in &processes {
                drained &= exited(process)?;
            }
            if drained {
                return Ok(());
            }
            if Instant::now() >= end {
                return Err(io::Error::other("Windows job did not drain"));
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

pub(super) fn recover_job(
    run_id: &str,
    name: &str,
    pid: Option<u32>,
    creation: Option<u64>,
) -> io::Result<()> {
    let prefix = format!(r"Local\TachiRemoteRun-{run_id}-");
    if !name
        .strip_prefix(&prefix)
        .is_some_and(|suffix| suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(io::Error::other("invalid remote job name"));
    }
    let name = wide(name.as_ref())?;
    // SAFETY: validated, terminated name; never inherit the recovery handle.
    let raw = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, 0, name.as_ptr()) };
    let job = if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32) {
            return Err(error);
        }
        None
    } else {
        // SAFETY: successful open returns one owned job handle.
        let job = Job(unsafe { OwnedHandle::from_raw_handle(raw) });
        job.terminate()?;
        Some(job)
    };
    let root = match (pid, creation) {
        (Some(pid), Some(time)) if pid > 0 && time > 0 => match open_process(pid)? {
            Some(handle) if creation_time(&handle)? == time => Some(handle),
            _ => None,
        },
        (None, None) if job.is_some() => None,
        _ => return Err(io::Error::other("unverifiable root process identity")),
    };
    let end = Instant::now() + DRAIN_TIMEOUT;
    loop {
        let empty = match &job {
            Some(job) => job.active()? == 0,
            None => true,
        };
        if empty && root.as_ref().map(exited).transpose()?.unwrap_or(true) {
            return Ok(());
        }
        if job.is_none() || Instant::now() >= end {
            return Err(io::Error::other("cannot prove remote process tree drained"));
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_a2a::config::{read_operator_file, GatewayConfig};
    use crate::remote_a2a::transport::acquire_gateway_supervisor_lock;
    use std::fs;
    use std::os::windows::fs::symlink_file;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;

    fn launch(args: &[&str]) -> JobChild {
        let (job, _) = Job::create("test").unwrap();
        let mut cmd = std::process::Command::new(std::env::var_os("ComSpec").unwrap());
        cmd.args(["/d", "/c"])
            .args(args)
            .env("PATH", std::env::var_os("PATH").unwrap());
        let child = job.spawn_suspended(&cmd, Launch::Preparation).unwrap();
        assert_eq!(child.job.active().unwrap(), 1);
        assert!(!exited(&child.process).unwrap());
        child.resume().unwrap();
        child
    }

    async fn descendant(child: &JobChild) -> OwnedHandle {
        use windows_sys::Win32::System::JobObjects::JobObjectBasicProcessIdList;
        // JOBOBJECT_BASIC_PROCESS_ID_LIST with space for the variable PID tail.
        #[repr(C)]
        #[derive(Default)]
        struct Pids {
            assigned: u32,
            count: u32,
            ids: [usize; 8],
        }
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let mut pids = Pids::default();
            // SAFETY: buffer is aligned and sized for eight ULONG_PTR entries.
            unsafe {
                checked(QueryInformationJobObject(
                    child.job.0.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    (&raw mut pids).cast(),
                    size_of_val(&pids) as u32,
                    null_mut(),
                ))
                .unwrap();
            }
            for &pid in &pids.ids[..pids.count as usize] {
                if pid != child.pid as usize {
                    if let Some(process) = open_process(pid as u32).unwrap() {
                        assert!(!exited(&process).unwrap());
                        return process;
                    }
                }
            }
            assert!(Instant::now() < end, "no live descendant");
            tokio::time::sleep(POLL).await;
        }
    }

    #[tokio::test]
    async fn job_captures_both_streams_and_bounds_verbose_output() {
        let child = launch(&[
            "echo",
            "hello",
            "&",
            "echo",
            "diagnostic",
            "1>&2",
            "&",
            "exit",
            "/b",
            "17",
        ]);
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), Some(17));
        child.reap().await.unwrap();
        assert_eq!(child.job.active().unwrap(), 0);
        let stdout = child.stdout.unwrap().await.unwrap().unwrap();
        let stderr = child._stderr.await.unwrap().unwrap();
        assert_eq!(String::from_utf8(stdout).unwrap().trim(), "hello");
        assert_eq!(String::from_utf8(stderr).unwrap().trim(), "diagnostic");

        let child = launch(&[
            "for",
            "/L",
            "%i",
            "in",
            "(1,1,5000)",
            "do",
            "@echo",
            "0123456789abcdef",
        ]);
        assert!(tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        child.reap().await.unwrap();
        assert_eq!(
            child.stdout.unwrap().await.unwrap().unwrap().len(),
            super::super::executor::MAX_ADAPTER_OUTPUT_BYTES + 1
        );
    }

    #[tokio::test]
    async fn terminating_job_drains_descendant_after_leader_exit() {
        let child = launch(&["start", "/b", "ping.exe", "-n", "60", "127.0.0.1"]);
        assert!(tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        let ping = descendant(&child).await;
        child.reap().await.unwrap();
        assert!(exited(&ping).unwrap());
        assert_eq!(child.job.active().unwrap(), 0);
    }

    #[tokio::test]
    async fn closing_only_job_handle_kills_root_and_descendant() {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("exclusive");
        let sentinel = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        // SAFETY: the deliberately inheritable sentinel is retained through spawn.
        unsafe {
            checked(SetHandleInformation(
                sentinel.as_raw_handle(),
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))
            .unwrap();
        }
        let child = launch(&["ping.exe", "-n", "60", "127.0.0.1"]);
        drop(sentinel);
        let ping = descendant(&child).await;
        File::open(path).expect("non-stdio handle escaped the allowlist");
        assert!(!exited(&child.process).unwrap());
        // Simulate a gateway crash: no TerminateJobObject and no PID signals.
        drop(child.job);
        tokio::time::timeout(DRAIN_TIMEOUT, async {
            while !exited(&child.process).unwrap() || !exited(&ping).unwrap() {
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .expect("a leaked job handle kept the tree alive");
    }

    #[test]
    fn access_denied_is_never_treated_as_a_missing_job() {
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        use windows_sys::Win32::Security::Authorization::{SetSecurityInfo, SE_KERNEL_OBJECT};
        use windows_sys::Win32::Security::{
            InitializeAcl, ACL, ACL_REVISION, DACL_SECURITY_INFORMATION,
        };
        let (job, name) = Job::create("test").unwrap();
        let mut empty = ACL::default();
        // SAFETY: install an empty DACL on this test's fresh job. Existing
        // handle rights are retained but recovery cannot reopen the job.
        unsafe {
            checked(InitializeAcl(
                &mut empty,
                size_of::<ACL>() as u32,
                ACL_REVISION,
            ))
            .unwrap();
            assert_eq!(
                SetSecurityInfo(
                    job.0.as_raw_handle(),
                    SE_KERNEL_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    &empty,
                    null()
                ),
                0
            );
        }
        let err = recover_job("test", &name, Some(std::process::id()), Some(1)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    }

    #[test]
    fn a_missing_job_requires_proof_the_recorded_root_is_gone() {
        let (job, name) = Job::create("test").unwrap();
        drop(job);
        let pid = std::process::id();
        let process = open_process(pid).unwrap().unwrap();
        let time = creation_time(&process).unwrap();
        assert!(recover_job("test", &name, None, None).is_err());
        assert!(recover_job("test", &name, Some(pid), Some(time)).is_err());
        recover_job("test", &name, Some(pid), Some(time + 1)).unwrap();
        assert!(!exited(&process).unwrap());
    }

    // Install a protected DACL even in a permissive runner TEMP directory.
    fn permissions(path: &Path, extra: &str) {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, WRITE_DAC,
        };
        let sid = UserSid::process().unwrap().text().unwrap();
        let file = fs::OpenOptions::new()
            .access_mode(READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .unwrap();
        crate::managed_run_control::windows_status::tests::set_fixture_dacl(
            &file,
            &format!("D:P(A;;FA;;;{sid}){extra}"),
            true,
        );
    }

    #[tokio::test]
    async fn restricted_review_keeps_bidirectional_pipes_inside_job() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let root = checked_dir_path(temp.path()).unwrap();
        permissions(&root, "");
        let run = root.join("review");
        let worker = Worker::prepare(&run, false).unwrap();
        let mut cmd = std::process::Command::new(std::env::var_os("ComSpec").unwrap());
        cmd.current_dir(run.join("worktree")).args([
            "/d", "/q", "/v:on", "/c", "set", "/p", "line=", "&", "echo", "!line!",
        ]);
        let mut child = Job::create("review")
            .unwrap()
            .0
            .spawn_suspended(&cmd, Launch::Review(&worker))
            .unwrap();
        let (mut input, mut output) = child.native.take().unwrap();
        child.resume().unwrap();
        let mut text = String::new();
        tokio::time::timeout(Duration::from_secs(15), async {
            input.write_all(b"turn-response\r\n").await.unwrap();
            input.flush().await.unwrap();
            drop(input);
            output.read_to_string(&mut text).await.unwrap();
            assert!(child.wait().await.unwrap().success());
        })
        .await
        .unwrap();
        child.reap().await.unwrap();
        assert_eq!(text.trim(), "turn-response");
    }

    #[test]
    fn restricted_worker_probe() {
        let Some(root) = std::env::var_os("TACHI_TEST_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let restricted = std::env::var("TACHI_TEST_RESTRICTED").unwrap() == "yes";
        let access = |result: io::Result<()>| {
            if restricted {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
            } else {
                result.unwrap();
            }
        };
        for name in ["home/key", "sibling/runtime/secret.txt"] {
            access(fs::read(root.join(name)).map(|_| ()));
        }
        let tracked = root.join("run/worktree/tracked.txt");
        assert_eq!(fs::read(&tracked).unwrap(), b"tracked");
        for path in [tracked, root.join("run/verified-bin/fixed.txt")] {
            access(fs::OpenOptions::new().write(true).open(path).map(|_| ()));
        }
        access(File::create(root.join("run/worktree/new.txt")).map(|_| ()));
        let local = root.join("run/runtime/local.txt");
        fs::write(&local, b"ok").unwrap();
        assert_eq!(fs::read(&local).unwrap(), b"ok");
        // Verify TokenDefaultDacl permits unnamed pipe creation for child stdio inside restricted workers.
        let piped = std::process::Command::new(std::env::var_os("ComSpec").unwrap())
            .args(["/d", "/c", "echo", "piped-child-ok"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(piped.status.success());
        assert_eq!(
            String::from_utf8_lossy(&piped.stdout).trim(),
            "piped-child-ok"
        );
        if restricted {
            let ps = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
            // Use a closed pipe (`FILE_TYPE_PIPE`) rather than `Command::output()`'s
            // implicit `Stdio::null()` (`\\.\NUL`, `FILE_TYPE_CHAR`), which causes
            // Windows PowerShell 5.1 to block on console input initialization.
            let mut ps_child = std::process::Command::new(ps)
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$PSModuleAutoLoadingPreference='None'; Import-Module Microsoft.PowerShell.Utility; @{ok='ps-ok'} | ConvertTo-Json -Compress",
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            drop(ps_child.stdin.take());
            let ps_out = ps_child.wait_with_output().unwrap();
            assert!(
                ps_out.status.success(),
                "powershell failed ({}): stdout={} stderr={}",
                ps_out.status,
                String::from_utf8_lossy(&ps_out.stdout),
                String::from_utf8_lossy(&ps_out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&ps_out.stdout).trim(),
                "{\"ok\":\"ps-ok\"}"
            );
        }
        for var in ["TACHI_TEST_PID", "TACHI_TEST_SIBLING_PID"] {
            let pid = std::env::var(var).unwrap().parse().unwrap();
            access(open_process(pid).map(|process| assert!(process.is_some())));
        }
        println!("kernel-probe-ok");
    }

    #[tokio::test]
    async fn restricted_job_denies_gateway_sibling_and_checkout_mutation() {
        protect_gateway_process().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = checked_dir_path(temp.path()).unwrap();
        permissions(&root, "");
        fs::create_dir(root.join("home")).unwrap();
        fs::write(root.join("home/key"), b"gateway").unwrap();
        permissions(&root.join("home/key"), "");
        let other_root = root.join("sibling");
        let other = Worker::prepare(&other_root, false).unwrap();
        fs::write(other_root.join("runtime/secret.txt"), b"other").unwrap();
        let mut sibling_cmd = std::process::Command::new(std::env::var_os("ComSpec").unwrap());
        sibling_cmd
            .current_dir(other_root.join("worktree"))
            .args(["/d", "/c", "ping.exe", "-n", "60", "127.0.0.1"])
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("TEMP", other_root.join("runtime"))
            .env("TMP", other_root.join("runtime"));
        let sibling_child = Job::create("sibling")
            .unwrap()
            .0
            .spawn_suspended(&sibling_cmd, Launch::Verify(&other))
            .unwrap();
        sibling_child.resume().unwrap();
        let run = root.join("run");
        let worker = Worker::prepare(&run, false).unwrap();
        fs::write(run.join("worktree/tracked.txt"), b"tracked").unwrap();
        let bin = run.join("verified-bin");
        fs::write(bin.join("fixed.txt"), b"fixed").unwrap();
        // Copy bytes only, so the probe executable inherits this run's RX grant.
        io::copy(
            &mut File::open(std::env::current_exe().unwrap()).unwrap(),
            &mut File::create(bin.join("probe.exe")).unwrap(),
        )
        .unwrap();
        let script = bin.join("probe.cmd");
        fs::write(
            &script,
            "@echo off\r\n\"%~dp0probe.exe\" restricted_worker_probe --nocapture\r\n",
        )
        .unwrap();
        // Same binary, Job Object and ACLs with and without the second access check.
        for restricted in [false, true] {
            let mut cmd = std::process::Command::new(&script);
            cmd.current_dir(run.join("worktree"))
                .env("TACHI_TEST_ROOT", &root)
                .env("TACHI_TEST_PID", std::process::id().to_string())
                .env("TACHI_TEST_SIBLING_PID", sibling_child.pid.to_string())
                .env(
                    "TACHI_TEST_RESTRICTED",
                    if restricted { "yes" } else { "no" },
                )
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("USERPROFILE", run.join("runtime"))
                .env("APPDATA", run.join("runtime"))
                .env("LOCALAPPDATA", run.join("runtime"))
                .env("TEMP", run.join("runtime"))
                .env("TMP", run.join("runtime"));
            let launch = if restricted {
                Launch::Verify(&worker)
            } else {
                Launch::Preparation
            };
            let child = Job::create("probe")
                .unwrap()
                .0
                .spawn_suspended(&cmd, launch)
                .unwrap();
            child.resume().unwrap();
            let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
                .await
                .unwrap()
                .unwrap();
            child.reap().await.unwrap();
            let stdout = child.stdout.unwrap().await.unwrap().unwrap();
            let stderr = child._stderr.await.unwrap().unwrap();
            let text = String::from_utf8_lossy(&stdout);
            assert!(
                status.success() && text.contains("kernel-probe-ok"),
                "{status}: {text} {}",
                String::from_utf8_lossy(&stderr)
            );
            if !restricted {
                fs::remove_file(run.join("worktree/new.txt")).unwrap();
                fs::remove_file(run.join("runtime/local.txt")).unwrap();
            }
        }
        sibling_child.reap().await.unwrap();
    }

    #[test]
    fn gateway_rejects_exposed_inputs_and_requires_disjoint_protected_runs() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let path = home.join("gateway.json");
        let key = home.join("key");
        let cert = home.join("cert");
        let origin = home.join("origin.db");
        let mut config = serde_json::json!({
            "schema_version": "tachi.remote_gateway.v1", "agent_identity_id": "gateway",
            "host_id": "destination", "issuer_id": "gateway-issuer", "trust_domain": "workspace:test",
            "home": home, "bind": "127.0.0.1:0", "certificate": cert,
            "private_key": key, "peer_ca": cert, "origin_database": origin,
            "peers": [{"agent_identity_id": "origin", "host_id": "source", "public_key_sha256": "a".repeat(64)}]
        });
        fs::write(&path, config.to_string()).unwrap();
        permissions(&path, "");
        for input in [&key, &cert, &origin] {
            fs::write(input, b"fixture").unwrap();
            permissions(input, "");
        }
        for private in [home, &key, &origin, &path] {
            permissions(private, "(A;;FR;;;WD)");
            let error = GatewayConfig::load(&path).unwrap_err();
            assert!(error.to_string().contains("DACL"), "{private:?}: {error}");
            permissions(private, "");
            GatewayConfig::load(&path).unwrap();
        }
        permissions(&cert, "(A;;FW;;;WD)");
        assert!(GatewayConfig::load(&path)
            .unwrap_err()
            .to_string()
            .contains("DACL"));
        permissions(&cert, "(A;;FRFX;;;WD)");
        assert_eq!(read_operator_file(&cert, false).unwrap(), b"fixture");
        assert!(read_operator_file(&cert, true).is_err());
        GatewayConfig::load(&path).unwrap();

        let pinned = GatewayConfig::load(&path).unwrap();
        assert!(fs::rename(&origin, home.join("replaced.db")).is_err());
        drop(pinned);
        fs::rename(&origin, home.join("replaced.db")).unwrap();
        fs::rename(home.join("replaced.db"), &origin).unwrap();

        let alias = home.join("alias");
        symlink_file(&path, &alias).unwrap();
        assert!(GatewayConfig::load(&alias).is_err());
        fs::remove_file(alias).unwrap();
        fs::hard_link(&key, home.join("key-copy")).unwrap();
        assert!(GatewayConfig::load(&path).is_err());
        fs::remove_file(home.join("key-copy")).unwrap();
        config["worker_runs_dir"] = serde_json::json!(home);
        fs::write(&path, config.to_string()).unwrap();
        assert!(GatewayConfig::load(&path)
            .unwrap_err()
            .to_string()
            .contains("worker_runs_dir"));
        config["execution_mode"] = serde_json::json!("execute");
        fs::write(&path, config.to_string()).unwrap();
        assert!(GatewayConfig::load(&path)
            .unwrap_err()
            .to_string()
            .contains("disjoint"));
        config["worker_runs_dir"] = serde_json::Value::Null;
        fs::write(&path, config.to_string()).unwrap();
        assert!(GatewayConfig::load(&path)
            .unwrap_err()
            .to_string()
            .contains("requires"));
        let runs = tempfile::tempdir().unwrap();
        config["worker_runs_dir"] = serde_json::json!(runs.path().canonicalize().unwrap());
        fs::write(&path, config.to_string()).unwrap();
        permissions(runs.path(), "(A;;FR;;;WD)");
        assert!(GatewayConfig::load(&path)
            .unwrap_err()
            .to_string()
            .contains("DACL"));
        permissions(runs.path(), "");
        let accepted = GatewayConfig::load(&path).unwrap();
        assert_eq!(
            accepted.canonical_worker_runs_dir,
            Some(checked_dir_path(runs.path()).unwrap())
        );
        assert!(fs::rename(runs.path(), home.join("moved-runs")).is_err());
        drop(accepted);
    }

    #[test]
    fn supervisor_pins_the_name_and_locks_one_byte_until_drop() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let path = home.join("remote-gateway.lock");
        permissions(home, "(A;;FR;;;WD)");
        assert!(acquire_gateway_supervisor_lock(home).is_err());
        assert!(!path.exists());
        permissions(home, "");
        let target = home.join("target");
        fs::write(&target, b"untouched").unwrap();
        permissions(&target, "");
        symlink_file(&target, &path).unwrap();
        assert!(acquire_gateway_supervisor_lock(home).is_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&target, &path).unwrap();
        assert!(acquire_gateway_supervisor_lock(home).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"").unwrap();
        permissions(&path, "(A;;FR;;;WD)");
        assert!(acquire_gateway_supervisor_lock(home).is_err());
        permissions(&path, "");
        let lock = acquire_gateway_supervisor_lock(home).unwrap();
        assert_eq!(
            acquire_gateway_supervisor_lock(home)
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_LOCK_VIOLATION as i32)
        );
        assert!(fs::rename(&path, home.join("renamed")).is_err());
        assert!(fs::remove_file(&path).is_err());
        drop(lock);
        fs::remove_file(&path).unwrap();
        acquire_gateway_supervisor_lock(home).unwrap();
        assert_eq!(fs::read(target).unwrap(), b"untouched");
    }

    #[test]
    fn gitdir_is_relative_to_the_verified_checkout_and_refuses_junctions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("checkout");
        let git = temp.path().join("metadata");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&git).unwrap();
        fs::write(root.join(".git"), "gitdir: ../metadata\r\n").unwrap();
        let (checkout, resolved) = resolve_pinned_git_dir(&root.canonicalize().unwrap()).unwrap();
        assert_eq!(
            checkout.canonicalize().unwrap(),
            root.canonicalize().unwrap()
        );
        assert_eq!(
            resolved.canonicalize().unwrap(),
            git.canonicalize().unwrap()
        );
        let alias = temp.path().join("alias");
        fs::create_dir(&alias).unwrap();
        crate::managed_run_control::windows_status::tests::convert_to_junction(&alias, &git)
            .unwrap();
        let request = git.join("request");
        fs::write(&request, b"private").unwrap();
        permissions(&request, "");
        assert_eq!(read_operator_file(&request, true).unwrap(), b"private");
        assert!(read_operator_file(&alias.join("request"), true).is_err());
        fs::write(root.join(".git"), "gitdir: ../alias").unwrap();
        assert!(resolve_pinned_git_dir(&root).is_err());
        fs::remove_dir(alias).unwrap();
    }
}
