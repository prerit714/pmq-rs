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
