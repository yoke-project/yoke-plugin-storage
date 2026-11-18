//! The host's storage as a Yoke Plugin: UDisks2 for the drives, the block devices and what is done to
//! them, the kernel for the mounts, the free space and the I/O.
//!
//! `backend` talks to UDisks2 and reads the kernel's files, and knows nothing of Yoke; `guard` says what a
//! change would do and why it would be refused; `plugin` is the Plugin around both.

pub mod backend;
pub mod guard;
pub mod plugin;
