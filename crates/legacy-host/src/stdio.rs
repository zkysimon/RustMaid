//! Retain private protocol handles before CPython or any extension starts.
use std::fs::File;
use std::io;

#[cfg(unix)]
pub fn isolate() -> io::Result<(File, File)> {
    use std::os::fd::{AsFd, AsRawFd};
    let input = io::stdin().as_fd().try_clone_to_owned()?.into();
    let output = io::stdout().as_fd().try_clone_to_owned()?.into();
    let null = File::open("/dev/null")?;
    // dup2 changes the process descriptors also used by C extensions and subprocesses.
    for (from, to) in [
        (libc::STDERR_FILENO, libc::STDOUT_FILENO),
        (null.as_raw_fd(), libc::STDIN_FILENO),
    ] {
        if unsafe { libc::dup2(from, to) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((input, output))
}

#[cfg(windows)]
pub fn isolate() -> io::Result<(File, File)> {
    use std::os::windows::io::RawHandle;
    use std::os::windows::io::{AsHandle, AsRawHandle, IntoRawHandle};

    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;

    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "SetStdHandle"]
        fn set_std_handle(which: u32, handle: RawHandle) -> i32;
    }

    extern "C" {
        fn _dup2(from: i32, to: i32) -> i32;
        fn _open_osfhandle(handle: isize, flags: i32) -> i32;
        fn _close(fd: i32) -> i32;
    }

    let input = io::stdin().as_handle().try_clone_to_owned()?.into();
    let output = io::stdout().as_handle().try_clone_to_owned()?.into();
    let null = File::open("NUL")?;
    // The CRT owns its descriptors, independently of the Win32 process handles.
    // Give it a duplicate since closing a CRT fd closes the underlying HANDLE.
    let handle = null.try_clone()?.into_raw_handle();
    let fd = unsafe { _open_osfhandle(handle as isize, 0) };
    if fd < 0 {
        // _open_osfhandle only takes ownership on success.
        use std::os::windows::io::FromRawHandle;
        drop(unsafe { File::from_raw_handle(handle) });
        return Err(io::Error::other("could not attach NUL to the CRT"));
    }
    let redirected = unsafe { _dup2(fd, 0) == 0 && _dup2(2, 1) == 0 };
    unsafe { _close(fd) };
    if !redirected {
        return Err(io::Error::other(
            "could not redirect C runtime standard streams",
        ));
    }
    // Win32 and the CRT must agree for Rust, Python, DLLs and child processes.
    let stderr = io::stderr().as_handle().try_clone_to_owned()?;
    if unsafe { set_std_handle(STD_OUTPUT_HANDLE, stderr.as_raw_handle()) } == 0
        || unsafe { set_std_handle(STD_INPUT_HANDLE, null.as_raw_handle()) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // Distinct stdin/stdout handles stay valid when a DLL initializes its own CRT fds.
    // SetStdHandle does not take ownership; they live until process exit.
    let _ = null.into_raw_handle();
    let _ = stderr.into_raw_handle();
    Ok((input, output))
}
