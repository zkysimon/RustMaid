//! Windows object creation and DACL checks shared by local backups and session conversion.
use std::{
    ffi::{c_void, CStr},
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::Path,
    ptr::null_mut,
};

use windows_sys::Win32::{
    Foundation::{LocalFree, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorA,
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        EqualSid, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
};

pub const DIRECTORY_DACL: &str = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
pub const FILE_DACL: &str = "D:P(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)";

// The Win32 descriptor and SDDL conversion APIs allocate with LocalAlloc.
pub struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

impl Local {
    pub fn descriptor(sddl: &str) -> io::Result<Self> {
        let wide: Vec<_> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut raw = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut raw,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(raw))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

fn wide_path(path: &Path) -> Vec<u16> {
    // Staging paths consist of the canonicalized parent and our own names.
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

pub fn create_directory(path: &Path, descriptor: &Local) -> io::Result<()> {
    if unsafe { CreateDirectoryW(wide_path(path).as_ptr(), &descriptor.attributes()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn create_file(path: &Path, descriptor: &Local) -> io::Result<File> {
    let handle = unsafe {
        CreateFileW(
            wide_path(path).as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &descriptor.attributes(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // CreateFileW returned an owned handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub struct Security {
    descriptor: Local,
    owner: PSID, // points into descriptor
}

impl Security {
    pub fn read(file: &File) -> io::Result<Self> {
        let mut raw = null_mut();
        let mut owner = null_mut();
        let error = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut raw,
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok(Self {
            descriptor: Local(raw),
            owner,
        })
    }

    pub fn same_owner(&self, other: &Self) -> bool {
        !self.owner.is_null()
            && !other.owner.is_null()
            && unsafe { EqualSid(self.owner, other.owner) } != 0
    }

    pub fn dacl(&self) -> io::Result<String> {
        let mut text = null_mut();
        if unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorA(
                self.descriptor.0,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let _buffer = Local(text.cast());
        // The result is a NUL-terminated SDDL string (the ACEs here use ASCII).
        Ok(unsafe { CStr::from_ptr(text.cast()) }
            .to_string_lossy()
            .into_owned())
    }

    pub fn require_private(&self, expected: &str) -> io::Result<()> {
        // Some filesystems ignore security attributes. Check the protected
        // flag and every ACE before handing a pathname to SQLite.
        let dacl = self.dacl()?;
        let mut rules = dacl.split('(');
        let protected = rules.next().is_some_and(|flags| flags.contains('P'));
        let mut actual: Vec<_> = rules.collect();
        let mut wanted: Vec<_> = expected.split('(').skip(1).collect();
        // All three requested ACEs grant full access, so their order is immaterial.
        actual.sort_unstable();
        wanted.sort_unstable();
        if protected && actual == wanted {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Staging filesystem did not apply the required private ACL",
        ))
    }
}

pub(super) fn private_file(path: &Path) -> io::Result<File> {
    let file = create_file(path, &Local::descriptor(FILE_DACL)?)?;
    if let Err(err) = Security::read(&file).and_then(|info| info.require_private(FILE_DACL)) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(file)
}

pub(super) fn private_dir(path: &Path) -> io::Result<()> {
    create_directory(path, &Local::descriptor(DIRECTORY_DACL)?)?;
    let checked = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .and_then(|dir| {
            let meta = dir.metadata()?;
            if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid archive directory",
                ));
            }
            Security::read(&dir)?.require_private(DIRECTORY_DACL)
        });
    if checked.is_err() {
        let _ = fs::remove_dir(path);
    }
    checked
}
