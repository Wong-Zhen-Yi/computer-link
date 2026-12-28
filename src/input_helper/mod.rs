//! Lets a Windows host click and type in windows that have administrator
//! rights, through a small helper that has them too.
//!
//! Windows drops input from an ordinary program while the pointer or focus is
//! on a window with higher rights, and still reports it as sent. A Windows
//! Security prompt under the pointer then traps it: not even moves get
//! through. The rest of the host stays an ordinary program. `main.rs` is the
//! helper, `cl config` installs it, and a scheduled task runs it with
//! administrator rights while a desktop session lasts.

// The host writes this format and the helper, which has its own copy, reads it.
#[allow(dead_code)]
pub(crate) mod wire;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{Helper, Setup, install_script, program, remove_script, setup_state};
