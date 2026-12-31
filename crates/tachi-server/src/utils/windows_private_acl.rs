//! Owner-only Windows private file ACL creation and validation primitives.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{LocalFree, ERROR_NO_TOKEN, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    CopySid, EqualSid, GetAce, GetLengthSid, GetSecurityDescriptorControl, GetTokenInformation,
    IsValidAcl, IsValidSid, TokenUser, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, TOKEN_QUERY,
    TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, GetFileType, BY_HANDLE_FILE_INFORMATION, FILE_ALL_ACCESS,
    FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_TYPE_DISK,
};
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
};

pub(crate) fn file_information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file is retained and information is a writable correctly sized buffer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(information)
}

pub(crate) fn validate_regular(
    file: &File,
    label: &str,
) -> Result<BY_HANDLE_FILE_INFORMATION, String> {
    let information = file_information(file).map_err(|error| error.to_string())?;
    // SAFETY: GetFileType only inspects the retained handle.
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
        || information.dwFileAttributes
            & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE)
            != 0
    {
        return Err(format!("{label} is not an admitted regular file"));
    }
    Ok(information)
}

pub(crate) struct LocalAllocation(pub(crate) *mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: each non-null allocation comes from a LocalAlloc-based API.
        unsafe { LocalFree(self.0) };
    }
}

pub(crate) struct UserSid(Vec<usize>);

impl UserSid {
    pub(crate) fn pointer(&self) -> PSID {
        self.0.as_ptr().cast_mut().cast()
    }

    pub(crate) fn current() -> Result<Self, String> {
        let mut token: HANDLE = null_mut();
        // SAFETY: pseudo-handles are valid for the call and token is writable.
        if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NO_TOKEN as i32) {
                return Err(format!("open effective Windows identity: {error}"));
            }
            // SAFETY: the process pseudo-handle is valid and token is writable.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return Err(format!(
                    "open Windows identity: {}",
                    io::Error::last_os_error()
                ));
            }
        }
        // SAFETY: the successful token open returned an owned handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut length = 0;
        // SAFETY: this is the documented buffer-size query.
        unsafe {
            GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut length)
        };
        if !(size_of::<TOKEN_USER>() as u32..=64 * 1024).contains(&length) {
            return Err("Windows identity returned an invalid token size".into());
        }
        let mut buffer = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
        // SAFETY: usize storage provides alignment and at least length bytes.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            )
        } == 0
        {
            return Err(format!(
                "read Windows identity: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: a successful TokenUser query populated an aligned TOKEN_USER.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        // SAFETY: the SID pointer belongs to the live token-information buffer.
        if unsafe { IsValidSid(user.User.Sid) } == 0 {
            return Err("Windows identity returned an invalid SID".into());
        }
        // SAFETY: the SID was validated above.
        let length = unsafe { GetLengthSid(user.User.Sid) };
        let mut sid = Self(vec![0usize; (length as usize).div_ceil(size_of::<usize>())]);
        // SAFETY: the destination has at least length writable bytes.
        if unsafe { CopySid(length, sid.0.as_mut_ptr().cast(), user.User.Sid) } == 0 {
            return Err(format!(
                "copy Windows identity: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(sid)
    }

    pub(crate) fn text(&self) -> Result<String, String> {
        let mut text = null_mut();
        // SAFETY: this SID is validated and text is a writable output pointer.
        if unsafe { ConvertSidToStringSidW(self.pointer(), &mut text) } == 0 {
            return Err(format!(
                "format Windows identity: {}",
                io::Error::last_os_error()
            ));
        }
        let allocation = LocalAllocation(text.cast());
        let mut length = 0;
        // SAFETY: ConvertSidToStringSidW returned a terminated allocated string.
        while unsafe { *text.add(length) } != 0 {
            length += 1;
        }
        // SAFETY: length covers only initialized UTF-16 before the terminator.
        let result = String::from_utf16(unsafe { std::slice::from_raw_parts(text, length) })
            .map_err(|error| format!("decode Windows identity: {error}"));
        drop(allocation);
        result
    }
}

pub(crate) struct PrivateSecurity {
    pub(crate) descriptor: LocalAllocation,
}

impl PrivateSecurity {
    pub(crate) fn current() -> Result<Self, String> {
        let owner = UserSid::current()?.text()?;
        Self::from_sddl(&format!("O:{owner}D:P(A;;FA;;;{owner})"))
    }

    pub(crate) fn from_sddl(text: &str) -> Result<Self, String> {
        let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor = null_mut();
        // SAFETY: the input is terminated and descriptor is an output pointer.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(format!("build private ACL: {}", io::Error::last_os_error()));
        }
        Ok(Self {
            descriptor: LocalAllocation(descriptor),
        })
    }

    pub(crate) fn descriptor_ptr(&self) -> *mut c_void {
        self.descriptor.0
    }
}

pub(crate) fn validate_private(file: &File, label: &str) -> Result<(), String> {
    if validate_regular(file, label)?.nNumberOfLinks != 1 {
        return Err(format!("private {label} has multiple hard links"));
    }
    let user = UserSid::current()?;
    let mut owner = null_mut();
    let mut dacl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the file is open with READ_CONTROL and all output pointers are valid.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    let _descriptor = LocalAllocation(descriptor);
    if status != 0 || descriptor.is_null() || owner.is_null() || dacl.is_null() {
        return Err(format!("inspect private {label} ACL: Win32 {status}"));
    }
    let mut control = 0;
    let mut revision = 0;
    // SAFETY: every pointer lies in the security descriptor returned by Windows.
    let valid = unsafe {
        IsValidSid(owner) != 0
            && EqualSid(owner, user.pointer()) != 0
            && IsValidAcl(dacl) != 0
            && GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) != 0
            && control & SE_DACL_PROTECTED != 0
            && (*dacl).AceCount == 1
    };
    if !valid {
        return Err(format!(
            "private {label} owner or protected DACL is not current-user-only"
        ));
    }
    let mut ace = null_mut();
    // SAFETY: a valid ACL with one entry was established above.
    if unsafe { GetAce(dacl, 0, &mut ace) } == 0 || ace.is_null() {
        return Err(format!("private {label} DACL has no valid owner ACE"));
    }
    // SAFETY: a valid ACL's first ACE starts with ACE_HEADER. The type/size
    // guards precede all access to the ACCESS_ALLOWED_ACE payload and its SID.
    let admitted = unsafe {
        let header = &*ace.cast::<ACE_HEADER>();
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || header.AceFlags != 0
            || usize::from(header.AceSize) < offset_of!(ACCESS_ALLOWED_ACE, SidStart) + 8
        {
            false
        } else {
            let allowed = &*ace.cast::<ACCESS_ALLOWED_ACE>();
            let sid: PSID = (&allowed.SidStart as *const u32).cast_mut().cast();
            let sid_length = 8 + 4 * usize::from(*sid.cast::<u8>().add(1));
            allowed.Mask == FILE_ALL_ACCESS
                && sid_length + offset_of!(ACCESS_ALLOWED_ACE, SidStart)
                    <= usize::from(header.AceSize)
                && IsValidSid(sid) != 0
                && GetLengthSid(sid) as usize + offset_of!(ACCESS_ALLOWED_ACE, SidStart)
                    <= usize::from(header.AceSize)
                && EqualSid(sid, user.pointer()) != 0
        }
    };
    if !admitted {
        return Err(format!(
            "private {label} DACL grants access beyond its current owner"
        ));
    }
    Ok(())
}
