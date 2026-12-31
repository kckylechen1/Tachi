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
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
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
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, GetProcessTimes,
    InitializeProcThreadAttributeList, OpenProcess, ResumeThread, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};

fn check_access(file: &File, private: bool) -> io::Result<()> {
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
    if !trusted(security.owner) || (private && security.control & SE_DACL_PROTECTED == 0) {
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
    // Compare long handle names, with DOS and verbatim drive spellings unified.
    let fold = |path: &Path| {
        let path = path.to_string_lossy();
        PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(&path).to_lowercase())
    };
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

fn regular(file: &File) -> io::Result<()> {
    if validate_regular(file)
        .map_err(io::Error::other)?
        .nNumberOfLinks
        != 1
    {
        return Err(io::Error::other("remote gateway refuses hard links"));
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
fn git_path(file: &File) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = handle_path(file)?;
    let dos = path
        .to_str()
        .and_then(|p| p.strip_prefix(r"\\?\"))
        .ok_or("invalid local Git path")?;
    Ok(PathBuf::from(dos))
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

pub(super) struct Job(OwnedHandle);

impl Job {
    pub(super) fn create(run_id: &str) -> io::Result<(Self, String)> {
        let name = format!(
            r"Local\TachiRemoteRun-{run_id}-{}",
            uuid::Uuid::new_v4().simple()
        );
        let encoded = wide(name.as_ref())?;
        let sid = UserSid::process()
            .and_then(|user| user.text())
            .map_err(io::Error::other)?;
        let sddl = wide(format!("O:{sid}D:P(A;;GA;;;{sid})").as_ref())?;
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        // SAFETY: both strings are terminated. The private descriptor lives
        // through CreateJobObjectW, which copies it. Capture last error before free.
        let (raw, error) = unsafe {
            checked(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut attributes.lpSecurityDescriptor,
                null_mut(),
            ))?;
            SetLastError(0);
            let raw = CreateJobObjectW(&attributes, encoded.as_ptr());
            let error = GetLastError();
            LocalFree(attributes.lpSecurityDescriptor);
            (raw, error)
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

    fn terminate(&self) -> io::Result<()> {
        // SAFETY: this retained job handle has termination rights.
        unsafe { checked(TerminateJobObject(self.0.as_raw_handle(), 1)) }
    }

    pub(super) fn spawn_suspended(self, cmd: &std::process::Command) -> io::Result<JobChild> {
        let program = Path::new(cmd.get_program());
        let program = if program == Path::new("git") {
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join("git.exe"))
                .find(|exe| exe.is_file())
                .ok_or_else(|| io::Error::other("git.exe not found on PATH"))?
        } else if program.is_absolute() {
            program.to_path_buf()
        } else {
            return Err(io::Error::other("expected absolute Windows executable"));
        };
        let application = wide(program.as_os_str())?;
        let mut line = Vec::new();
        for arg in std::iter::once(program.as_os_str()).chain(cmd.get_args()) {
            if !line.is_empty() {
                line.push(32);
            }
            append_arg(&mut line, arg)?;
        }
        line.push(0);
        let cwd = cmd
            .get_current_dir()
            .map(|dir| wide(dir.as_os_str()))
            .transpose()?;
        // Use only the explicitly supplied worker environment, plus SystemRoot
        // required for Windows side-by-side activation. Never inherit the gateway environment.
        let mut vars = std::collections::BTreeMap::new();
        vars.insert(
            "SYSTEMROOT".to_owned(),
            std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("missing SystemRoot"))?,
        );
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

        let (stdin, input) = pipe()?;
        let (stdout, output) = pipe()?;
        let (stderr, error) = pipe()?;
        drop(input); // EOF on stdin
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
                checked(CreateProcessW(
                    application.as_ptr(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    EXTENDED_STARTUPINFO_PRESENT
                        | CREATE_UNICODE_ENVIRONMENT
                        | CREATE_NO_WINDOW
                        | CREATE_SUSPENDED,
                    env.as_ptr().cast(),
                    cwd.as_ref().map_or(null(), |p| p.as_ptr()),
                    (&raw const startup).cast(),
                    &mut info,
                ))
            })();
            DeleteProcThreadAttributeList(list);
            result
        };
        result?;
        // SAFETY: successful creation transfers both handles to this supervisor.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(info.hProcess),
                OwnedHandle::from_raw_handle(info.hThread),
            )
        };
        Ok(JobChild {
            job: self,
            process,
            thread,
            pid: info.dwProcessId,
            stdout: capture(stdout),
            _stderr: capture(stderr),
        })
    }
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

pub(super) struct JobChild {
    job: Job,
    process: OwnedHandle,
    thread: OwnedHandle,
    pub pid: u32,
    pub stdout: tokio::task::JoinHandle<io::Result<Vec<u8>>>,
    _stderr: tokio::task::JoinHandle<io::Result<Vec<u8>>>,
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

    pub(super) async fn reap(&self) -> io::Result<()> {
        self.job.terminate()?;
        let end = Instant::now() + DRAIN_TIMEOUT;
        while self.job.active()? != 0 || !exited(&self.process)? {
            if Instant::now() >= end {
                return Err(io::Error::other("Windows job did not drain"));
            }
            tokio::time::sleep(POLL).await;
        }
        Ok(())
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
        let child = job.spawn_suspended(&cmd).unwrap();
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
        let stdout = child.stdout.await.unwrap().unwrap();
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
            child.stdout.await.unwrap().unwrap().len(),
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

    #[test]
    fn gateway_rejects_exposed_inputs_and_execution_before_startup() {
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
        assert_eq!(
            GatewayConfig::load(&path).unwrap_err().to_string(),
            "remote gateway execute mode is not supported on Windows yet"
        );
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
