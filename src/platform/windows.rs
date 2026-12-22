use std::ffi::c_void;
use std::os::windows::io::RawHandle;

use tokio::process::{Child, Command};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

use crate::shell::Shell;

/// Builds the command for `argv`. It gets its own process group, so the
/// console's Ctrl-C reaches only the daemon.
pub fn build_command(argv: &[String], shell: Shell, command_line: Option<&str>) -> Command {
    let mut command = Command::new(&argv[0]);
    match (shell, command_line) {
        // cmd does not parse its command line the way other programs do.
        // With /s it strips the outer quotes and takes the rest literally.
        (Shell::Cmd, Some(line)) => {
            command.raw_arg(format!("/d /s /c \"{line}\""));
        }
        _ => {
            command.args(&argv[1..]);
        }
    }
    command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    command
}

/// A running command together with everything it spawned.
///
/// The process is put in a Job Object, so that children it detached (for
/// example with Start-Process) are killed too, and so that everything dies if
/// the daemon itself is killed. taskkill is the fallback when no Job Object
/// could be set up.
pub struct ProcessTree {
    job: HANDLE,
    pid: Option<u32>,
    killed: bool,
}

// SAFETY: a job handle may be used from any thread.
unsafe impl Send for ProcessTree {}

fn set_limits(job: HANDLE, flags: u32) -> bool {
    // SAFETY: the structure is plain data and outlives the call.
    unsafe {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = flags;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0
    }
}

impl ProcessTree {
    pub fn attach(child: &Child) -> ProcessTree {
        let mut tree = ProcessTree { job: std::ptr::null_mut(), pid: child.id(), killed: false };
        let Some(process) = child.raw_handle() else {
            return tree;
        };
        let process: RawHandle = process;
        // SAFETY: every handle passed is valid for the duration of the call,
        // and the job handle is closed on each path that does not keep it.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return tree;
            }
            if !set_limits(job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
                || AssignProcessToJobObject(job, process as HANDLE) == 0
            {
                CloseHandle(job);
                return tree;
            }
            tree.job = job;
        }
        tree
    }

    pub fn kill(&mut self) {
        self.killed = true;
        if !self.job.is_null() {
            // SAFETY: the job handle is open until release.
            unsafe {
                TerminateJobObject(self.job, 1);
            }
        } else if let Some(pid) = self.pid {
            let _ = std::process::Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).output();
        }
    }

    /// Called after the command has been waited for. If it ended by itself,
    /// processes it left in the background keep running, as they do after
    /// any shell command; if it was killed, they go with it.
    pub fn release(mut self) {
        if self.job.is_null() {
            return;
        }
        if !self.killed {
            set_limits(self.job, 0);
        }
        // SAFETY: the handle is open and not used again.
        unsafe {
            CloseHandle(self.job);
        }
        self.job = std::ptr::null_mut();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        if !self.job.is_null() {
            // SAFETY: the handle is open and not used again. Closing it kills
            // what is left in the job, which is right for a command that was
            // never waited for.
            unsafe {
                CloseHandle(self.job);
            }
        }
    }
}

/// The local time of day: hours, minutes, seconds.
pub fn local_clock() -> (u32, u32, u32) {
    // SAFETY: GetLocalTime fills in the structure it is given.
    unsafe {
        let mut now = std::mem::zeroed();
        GetLocalTime(&mut now);
        (u32::from(now.wHour), u32::from(now.wMinute), u32::from(now.wSecond))
    }
}

/// Whether the console understands ANSI colour codes; switches them on if
/// the console needs that.
pub fn ansi_colors() -> bool {
    crossterm::ansi_support::supports_ansi()
}

pub const OS_NAME: &str = std::env::consts::OS;
