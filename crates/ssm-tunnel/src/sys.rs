//! Process plumbing the supervisor needs. Copied from DBDelve's `db::ssh` and
//! `db::spawn`, which keep their own copies for SSH.
use std::{
    io,
    process::{Child, Command},
    sync::Mutex,
};

/// Spawns `command` while holding a process-wide lock.
///
/// macOS has no `pipe2`: std creates a child's pipes and only then marks them
/// close-on-exec, so a child another thread forks in between inherits them for
/// life. A watchdog whose stdin another child holds never sees its owner go.
/// The lock narrows that race for every spawn that goes through it, so a
/// consumer that starts other children should route them through here too
/// (DBDelve's `db::spawn` does).
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    static SPAWNING: Mutex<()> = Mutex::new(());
    let _alone = SPAWNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    command.spawn()
}

/// A line without its terminal escapes or control characters.
pub(crate) fn printable(line: &str) -> String {
    let mut printable = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(char) = chars.next() {
        if char == '\x1b' {
            if chars.next() == Some('[') {
                for char in chars.by_ref() {
                    if ('@'..='~').contains(&char) {
                        break;
                    }
                }
            }
        } else if !char.is_control() {
            printable.push(char);
        }
    }
    printable.trim().to_owned()
}

/// std hands a child the spawning thread's signal mask, and a worker thread
/// may block every signal: the CLI would ignore the watchdog's TERM. SIGTERM's
/// disposition too, since an ignored one survives exec just the same.
#[cfg(unix)]
pub(crate) fn unmask_signals(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: sigemptyset, pthread_sigmask and signal are async-signal-safe,
    // which is all a hook between fork and exec may call.
    unsafe {
        command.pre_exec(|| {
            let mut empty = std::mem::MaybeUninit::uninit();
            libc::sigemptyset(empty.as_mut_ptr());
            match libc::pthread_sigmask(libc::SIG_SETMASK, empty.as_ptr(), std::ptr::null_mut()) {
                0 => {}
                error => return Err(io::Error::from_raw_os_error(error)),
            }
            if libc::signal(libc::SIGTERM, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
pub(crate) fn kill_on_close_job(
    process: &impl std::os::windows::io::AsRawHandle,
) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    // SAFETY: null security attributes and a null name are documented as
    // valid, and a non-null handle is a fresh one nothing else owns.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(job) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: both handles are open for the length of the calls, and the
    // pointer and size describe `limits`.
    let assigned = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) != 0
            && AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) != 0
    };
    if !assigned {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}
