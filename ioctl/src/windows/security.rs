// Modified in OxMCP.
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree, MAX_PATH};
use windows_sys::Win32::Globalization::lstrlenW;
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_READ_ATTRIBUTES,
    GetVolumeInformationByHandleW,
};
use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Check a Win32 BOOL before another system call can replace its last error.
pub fn check(result: windows_sys::core::BOOL) -> io::Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// SAFETY: sid must point to a valid SID for the duration of this call.
unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: The caller supplies the live SID. On success the system allocates
    // a NUL-terminated wide string and transfers it to this call.
    unsafe {
        check(ConvertSidToStringSidW(sid, &mut text))?;
        let units = std::slice::from_raw_parts(text, lstrlenW(text) as usize);
        let result = String::from_utf16_lossy(units);
        LocalFree(text.cast());
        Ok(result)
    }
}

fn current_sid() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: OpenProcessToken returns a newly owned handle. The initial size
    // query makes room for TOKEN_USER and its SID in a pointer-aligned buffer.
    unsafe {
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = OwnedHandle::from_raw_handle(token);
        let mut size = 0;
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        ))?;
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        sid_text(user.User.Sid)
    }
}

/// Build a self-relative descriptor using the process user's SID.
pub fn user_descriptor(sddl: impl FnOnce(&str) -> String) -> io::Result<Vec<u8>> {
    let rule = sddl(&current_sid()?);
    if rule.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let wide: Vec<_> = rule.encode_utf16().chain([0]).collect();
    let (mut descriptor, mut len) = (null_mut(), 0);
    // SAFETY: The terminated string and both out-pointers are live. Copy
    // exactly the reported bytes before releasing the system allocation.
    unsafe {
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            &mut len,
        ))?;
        let bytes = std::slice::from_raw_parts(descriptor.cast::<u8>(), len as usize).to_vec();
        LocalFree(descriptor);
        Ok(bytes)
    }
}

pub(crate) struct SpillOptions(Vec<u8>);

impl SpillOptions {
    pub(crate) fn new() -> io::Result<Self> {
        // Set both the owner and the protected DACL at creation, even when
        // the temporary directory grants access to other local accounts.
        user_descriptor(|sid| format!("O:{sid}D:P(A;;FA;;;{sid})")).map(Self)
    }

    pub(crate) fn open(&self, path: &Path) -> io::Result<File> {
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // The result does not exist yet. Canonicalize its parent to get
        // extended-length drive or UNC syntax without changing the notice.
        if !path.is_absolute() || wide.len() >= MAX_PATH as usize {
            let (dir, name) = path
                .parent()
                .zip(path.file_name())
                .ok_or(io::ErrorKind::InvalidInput)?;
            wide = dir
                .canonicalize()?
                .join(name)
                .as_os_str()
                .encode_wide()
                .collect();
        }
        wide.push(0);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.as_ptr().cast_mut().cast(),
            bInheritHandle: 0,
        };
        // SAFETY: The path is terminated and the attributes and read-only
        // descriptor remain valid throughout this synchronous creation.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE | FILE_READ_ATTRIBUTES,
                0,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW transferred a new file handle to the caller.
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

pub(crate) fn volume_flags(file: &File) -> io::Result<u32> {
    let mut flags = 0;
    // SAFETY: Borrow the open file, request only the flags, and pass null
    // pointers with zero lengths for both optional string buffers.
    unsafe {
        check(GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        ))?;
    }
    Ok(flags)
}

pub(crate) fn require_persistent_acls(flags: u32) -> io::Result<()> {
    if flags & FILE_PERSISTENT_ACLS == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the temporary volume cannot protect result files with access control lists",
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn assert_owner_only(path: &Path) {
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
        GetSecurityDescriptorControl, OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;

    let file = File::open(path).unwrap();
    let (mut owner, mut acl, mut descriptor) = (null_mut(), null_mut(), null_mut());
    // SAFETY: The file handle is live. Windows returns the owner and ACL inside
    // the allocated descriptor, which stays live until the final LocalFree.
    unsafe {
        let status = GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        );
        assert_eq!(status, 0);
        assert!(!owner.is_null() && !acl.is_null());
        let (mut control, mut revision) = (0, 0);
        check(GetSecurityDescriptorControl(
            descriptor,
            &mut control,
            &mut revision,
        ))
        .unwrap();
        assert_ne!(control & SE_DACL_PROTECTED, 0);
        assert_eq!((*acl).AceCount, 1);
        let mut ace = null_mut();
        check(GetAce(acl, 0, &mut ace)).unwrap();
        let header = &*ace.cast::<windows_sys::Win32::Security::ACE_HEADER>();
        assert_eq!(u32::from(header.AceType), ACCESS_ALLOWED_ACE_TYPE);
        assert_eq!(header.AceFlags, 0);
        let allow = ace.cast::<ACCESS_ALLOWED_ACE>();
        assert_eq!((*allow).Mask, FILE_ALL_ACCESS);
        assert_ne!(EqualSid(owner, (&raw mut (*allow).SidStart).cast()), 0);
        assert_eq!(sid_text(owner).unwrap(), current_sid().unwrap());
        LocalFree(descriptor);
    }
}
