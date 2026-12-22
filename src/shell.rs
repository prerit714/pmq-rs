//! Shells a command can run in, and how each one is invoked.

use std::fmt;
use std::path::Path;

use crate::util::base64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Sh,
    Bash,
    /// Windows PowerShell 5.1.
    PowerShell,
    /// PowerShell 7 or later.
    Pwsh,
    Cmd,
}

pub const SHELL_NAMES: &str = "sh, bash, powershell, pwsh or cmd";

impl Shell {
    /// The shell used when neither the request nor `--shell` names one.
    pub fn platform_default() -> Shell {
        if cfg!(windows) { Shell::PowerShell } else { Shell::Sh }
    }

    pub fn parse(name: &str) -> Option<Shell> {
        Some(match name {
            "sh" => Shell::Sh,
            "bash" => Shell::Bash,
            "powershell" => Shell::PowerShell,
            "pwsh" => Shell::Pwsh,
            "cmd" => Shell::Cmd,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Shell::Sh => "sh",
            Shell::Bash => "bash",
            Shell::PowerShell => "powershell",
            Shell::Pwsh => "pwsh",
            Shell::Cmd => "cmd",
        }
    }

    /// The shell a script asks for in its first line, if it names one this
    /// program knows: `#!/usr/bin/env bash`, `#!/bin/sh`, `#!/usr/bin/pwsh`.
    pub fn from_shebang(script: &str) -> Option<Shell> {
        let first = script.lines().next()?.strip_prefix("#!")?;
        let mut words = first.split_whitespace();
        let mut program = words.next()?.rsplit('/').next()?;
        if program == "env" {
            program = words.find(|word| !word.starts_with('-'))?;
        }
        match program {
            "sh" | "dash" | "ash" => Some(Shell::Sh),
            "bash" => Some(Shell::Bash),
            "pwsh" => Some(Shell::Pwsh),
            _ => None,
        }
    }

    /// The extension a script file needs for this shell to run it.
    pub fn script_extension(self) -> &'static str {
        match self {
            Shell::Sh | Shell::Bash => "sh",
            Shell::PowerShell | Shell::Pwsh => "ps1",
            Shell::Cmd => "cmd",
        }
    }

    fn only_on_windows(self) -> Result<(), String> {
        if self == Shell::Cmd && !cfg!(windows) {
            return Err("shell \"cmd\" is only available on Windows".to_string());
        }
        Ok(())
    }

    /// The program and arguments that run `command_line` in this shell.
    pub fn command(self, command_line: &str) -> Result<Vec<String>, String> {
        self.only_on_windows()?;
        let name = self.as_str().to_string();
        Ok(match self {
            Shell::Sh | Shell::Bash => vec![name, "-c".into(), command_line.into()],
            Shell::PowerShell | Shell::Pwsh => vec![
                name,
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                powershell_wrapper(command_line),
            ],
            // The Windows process code replaces this command line: cmd has
            // its own quoting.
            Shell::Cmd => vec![name, "/d".into(), "/s".into(), "/c".into(), command_line.into()],
        })
    }

    /// The program and arguments that run the script file at `path`.
    pub fn script(self, path: &Path, args: &[String]) -> Result<Vec<String>, String> {
        self.only_on_windows()?;
        let name = self.as_str().to_string();
        let path = path.to_string_lossy().into_owned();
        let mut argv = match self {
            Shell::Sh | Shell::Bash => vec![name, path],
            Shell::PowerShell | Shell::Pwsh => vec![
                name,
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-File".into(),
                path,
            ],
            Shell::Cmd => vec![name, "/d".into(), "/c".into(), path],
        };
        argv.extend(args.iter().cloned());
        Ok(argv)
    }

    /// A script that prints the shell's version, for shells that have one.
    pub fn version_script(self) -> Option<&'static str> {
        match self {
            Shell::PowerShell | Shell::Pwsh => Some("$PSVersionTable.PSVersion.ToString()"),
            Shell::Bash => Some("echo \"$BASH_VERSION\""),
            Shell::Sh | Shell::Cmd => None,
        }
    }
}

impl fmt::Display for Shell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Appended to the user's script. It turns the outcome of the last statement
/// into the exit code: 0 if it succeeded, else the exit code of the last
/// native program, else 1. An explicit `exit N` in the script never reaches it.
const POWERSHELL_EXIT: &str = "\nexit $(if($?){0}elseif($LASTEXITCODE){$LASTEXITCODE}else{1})";

/// Returns a `-Command` argument that runs `command_line`.
///
/// - The script travels as base64 UTF-16, so the argument holds no character
///   that any command-line parser treats specially.
/// - `-Command`, not `-EncodedCommand`: with the latter PowerShell 5.1 writes
///   errors and progress records as CLIXML when stderr is not a console.
/// - Progress records are switched off and output is UTF-8; the default is
///   the console code page, which mangles non-ASCII text.
pub fn powershell_wrapper(command_line: &str) -> String {
    let mut raw = Vec::with_capacity(2 * (command_line.len() + POWERSHELL_EXIT.len()));
    for unit in command_line.encode_utf16().chain(POWERSHELL_EXIT.encode_utf16()) {
        raw.extend_from_slice(&unit.to_le_bytes());
    }
    format!(
        "$ProgressPreference='SilentlyContinue';\
         try{{[Console]::OutputEncoding=New-Object Text.UTF8Encoding $false;$OutputEncoding=[Console]::OutputEncoding}}catch{{}};\
         . ([scriptblock]::Create([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{}'))))",
        base64(&raw)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shebangs_name_a_shell() {
        assert_eq!(Shell::from_shebang("#!/bin/bash\necho"), Some(Shell::Bash));
        assert_eq!(Shell::from_shebang("#!/usr/bin/env bash\n"), Some(Shell::Bash));
        assert_eq!(Shell::from_shebang("#!/usr/bin/env -S bash -e\n"), Some(Shell::Bash));
        assert_eq!(Shell::from_shebang("#!/bin/sh -eu\n"), Some(Shell::Sh));
        assert_eq!(Shell::from_shebang("#!/usr/bin/python3\n"), None);
        assert_eq!(Shell::from_shebang("echo hi\n"), None);
    }

    #[test]
    fn a_script_runs_as_a_file_with_arguments() {
        let argv = Shell::Bash.script(Path::new("/x/jobs/a.script.sh"), &["one".into(), "two words".into()]).unwrap();
        assert_eq!(argv, ["bash", "/x/jobs/a.script.sh", "one", "two words"]);
    }

    #[test]
    fn the_powershell_wrapper_carries_no_special_characters() {
        let wrapper = powershell_wrapper("Write-Output \"a 'b' | c\"");
        let payload = wrapper.split('\'').nth(3).unwrap();
        assert!(payload.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')));
    }
}
