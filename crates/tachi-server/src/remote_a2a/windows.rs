//! Local NTFS authority for remote gateway inputs and state. Use the same
//! component-relative no-reparse walk as managed run status artifacts.
use crate::managed_run_control::windows_status::{
    file_security, handle_path, open_relative, validate_regular, DirectoryAuthority,
    PrivateSecurity, UserSid,
};
use std::fs::File;
use std::io;
use std::mem::offset_of;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use windows_sys::Wdk::Storage::FileSystem::{FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF};
use windows_sys::Win32::Foundation::{GENERIC_EXECUTE, GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Security::{
    EqualSid, GetAce, IsValidSid, IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    ACCESS_ALLOWED_ACE, ACE_HEADER, PSID, SE_DACL_PROTECTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::{
    ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, ACCESS_DENIED_OBJECT_ACE_TYPE,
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

pub(super) fn require_no_markers(path: &Path) -> Result<(), String> {
    use crate::managed_run_control::windows_status::AnchoredRunStatusOpenError;
    let anchor = match DirectoryAuthority::open(path, 0) {
        Ok(anchor) => anchor,
        Err(AnchoredRunStatusOpenError::Absent) => return Ok(()),
        Err(e) => return Err(format!("cannot inspect remote execution markers: {e}")),
    };
    let mut entries =
        std::fs::read_dir(handle_path(anchor.directory())?).map_err(|e| e.to_string())?;
    if entries.next().is_some() {
        return Err("Windows cannot recover remote execution markers".into());
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_a2a::config::{read_operator_file, GatewayConfig};
    use crate::remote_a2a::transport::acquire_gateway_supervisor_lock;
    use std::fs;
    use std::os::windows::fs::symlink_file;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;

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
