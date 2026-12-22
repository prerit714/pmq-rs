use tokio::process::{Child, Command};

use crate::shell::Shell;

/// Builds the command for `argv`. It gets its own process group: the
/// terminal's Ctrl-C reaches only the daemon, and the daemon can kill the
/// whole group.
pub fn build_command(argv: &[String], _shell: Shell, _command_line: Option<&str>) -> Command {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).process_group(0);
    command
}

/// A running command together with everything it spawned.
pub struct ProcessTree {
    group: Option<i32>,
}

impl ProcessTree {
    pub fn attach(child: &Child) -> ProcessTree {
        ProcessTree { group: child.id().and_then(|pid| i32::try_from(pid).ok()) }
    }

    /// Kills the whole process group. Call it only while the command has not
    /// been waited for, so the group id still belongs to it.
    pub fn kill(&mut self) {
        if let Some(group) = self.group.filter(|group| *group > 1) {
            // SAFETY: kill takes plain integers and touches no memory.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }

    /// Called after the command has been waited for. Processes it left in
    /// the background keep running, as they do after any shell command.
    pub fn release(self) {}
}

/// The local time of day: hours, minutes, seconds.
pub fn local_clock() -> (u32, u32, u32) {
    // SAFETY: time accepts a null pointer, and localtime_r writes only to the
    // tm value it is given.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut parts: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut parts).is_null() {
            return (0, 0, 0);
        }
        (parts.tm_hour as u32, parts.tm_min as u32, parts.tm_sec as u32)
    }
}

/// Whether the terminal understands ANSI colour codes.
pub fn ansi_colors() -> bool {
    std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

pub const OS_NAME: &str = std::env::consts::OS;
