//! Verify ownership and access on the actual file handle, including on NTFS
//! ancestors. A private child alone cannot protect against DELETE_CHILD above it.
use std::{
    ffi::{c_void, CStr},
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{addr_of, null_mut},
};

use anyhow::{ensure, Context, Result};
use pagermaid_backup::legacy::windows_security::{
    create_directory, Local, Security, DIRECTORY_DACL,
};
use windows_sys::Win32::{
    Foundation::{LocalFree, GENERIC_ALL, GENERIC_WRITE},
    Security::{
        Authorization::{ConvertSidToStringSidA, GetSecurityInfo, SE_FILE_OBJECT},
        GetAce, GetTokenInformation, TokenElevation, TokenUser, ACCESS_ALLOWED_ACE, ACE_HEADER,
        DACL_SECURITY_INFORMATION, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION, PSID,
        TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE, FILE_APPEND_DATA,
        FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, READ_CONTROL,
        WRITE_DAC, WRITE_OWNER,
    },
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

fn inspect(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn private_dir(path: &Path) -> io::Result<()> {
    create_directory(path, &Local::descriptor(DIRECTORY_DACL)?)?;
    Security::read(&inspect(path)?)?.require_private(DIRECTORY_DACL)
}

struct LocalBuffer(*mut c_void);
impl Drop for LocalBuffer {
    fn drop(&mut self) {
        // The security descriptor and SID conversion APIs allocate using LocalAlloc.
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    if sid.is_null() || unsafe { ConvertSidToStringSidA(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _allocation = LocalBuffer(text.cast());
    Ok(unsafe { CStr::from_ptr(text.cast()) }
        .to_string_lossy()
        .into_owned())
}

fn unelevated_user() -> io::Result<Option<String>> {
    let mut handle = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut length = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // A medium-integrity process of the same account must not control an elevated launch.
    if elevation.TokenIsElevated != 0 {
        return Ok(None);
    }
    // TOKEN_USER contains a pointer into this same, pointer-aligned output buffer.
    let mut data = [0usize; 64];
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(sid_string(unsafe {
        (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid
    })?))
}

fn trusted_sid(sid: &str, self_sid: Option<&str>) -> bool {
    Some(sid) == self_sid
        || matches!(
            sid,
            "S-1-5-18"
                | "S-1-5-32-544"
                | "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
        )
}

pub(super) fn trusted(path: &Path, directory: bool, ancestor: bool) -> Result<()> {
    let file = inspect(path)
        .with_context(|| format!("check installation permissions on {}", path.display()))?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let opened = file.metadata()?;
    ensure!(
        super::plain(&opened)
            && opened.is_dir() == directory
            && (directory || info.nNumberOfLinks == 1),
        "linked release member: {}",
        path.display()
    );
    let mut descriptor = null_mut();
    let mut owner = null_mut();
    let mut dacl = null_mut();
    let result = unsafe {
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
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result as i32).into());
    }
    let _allocation = LocalBuffer(descriptor);
    let self_sid = unelevated_user()?;
    ensure!(
        !dacl.is_null() && trusted_sid(&sid_string(owner)?, self_sid.as_deref()),
        "untrusted install ACL or owner: {}",
        path.display()
    );

    let mut writes = GENERIC_ALL
        | GENERIC_WRITE
        | DELETE
        | WRITE_DAC
        | WRITE_OWNER
        | FILE_DELETE_CHILD
        | FILE_WRITE_ATTRIBUTES
        | FILE_WRITE_EA;
    // On an ancestor a grant to create a sibling does not let it replace this child.
    if !ancestor {
        writes |= FILE_WRITE_DATA | FILE_APPEND_DATA;
    }
    for index in 0..unsafe { (*dacl).AceCount } {
        let mut ptr = null_mut();
        if unsafe { GetAce(dacl, index.into(), &mut ptr) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let header = unsafe { &*ptr.cast::<ACE_HEADER>() };
        if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
            || u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE
        {
            continue;
        }
        ensure!(
            u32::from(header.AceType) == ACCESS_ALLOWED_ACE_TYPE,
            "unsupported install ACL: {}",
            path.display()
        );
        let ace = unsafe { &*ptr.cast::<ACCESS_ALLOWED_ACE>() };
        if ace.Mask & writes != 0 {
            let sid = sid_string(addr_of!(ace.SidStart).cast_mut().cast())?;
            ensure!(
                sid == "S-1-3-4" || trusted_sid(&sid, self_sid.as_deref()),
                "install path is writable by another account: {}",
                path.display()
            );
        }
    }
    Ok(())
}
