//! What differs between operating systems: how a command's whole process
//! tree is killed, and the local clock.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

use std::path::{Path, PathBuf};

/// Where a program is, if it can be run: looked up on PATH the way the
/// operating system would, without running anything. Nothing is assumed to
/// be installed, so whoever needs a program asks here first and can say
/// plainly that it is missing.
pub fn find_program(name: &str) -> Option<PathBuf> {
    // On Windows `bash` means `bash.exe`, `bash.cmd` and so on.
    let endings: Vec<String> = if cfg!(windows) {
        let listed = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        std::iter::once(String::new()).chain(listed.split(';').map(str::to_string)).collect()
    } else {
        vec![String::new()]
    };
    let existing = |candidate: &Path| {
        endings
            .iter()
            .map(|ending| PathBuf::from(format!("{}{ending}", candidate.display())))
            .find(|path| path.is_file())
    };
    if name.contains(['/', std::path::MAIN_SEPARATOR]) {
        return existing(Path::new(name));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|folder| existing(&folder.join(name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_found_on_the_path_or_not_at_all() {
        let this = std::env::current_exe().unwrap();
        assert_eq!(find_program(this.to_str().unwrap()), Some(this), "a path is checked as it is");
        assert_eq!(find_program("surely-no-such-program-anywhere"), None);
        assert_eq!(find_program("/no/such/folder/program"), None);
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        let found = find_program(shell).expect("the system shell");
        assert!(found.is_file() && found.is_absolute(), "{found:?}");
    }
}
