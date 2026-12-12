//! The host's storage as a Yoke Plugin: UDisks2 for the drives, the block devices and what is done to
//! them, the kernel for the mounts, the free space and the I/O; and, where there is no UDisks2, the kernel
//! for everything it holds, read-only.
//!
//! `backend` talks to UDisks2 and reads the kernel's files, and knows nothing of Yoke; `guard` says what a
//! change would do and why it would be refused; `plugin` is the Plugin around both; `history` the disks' recent I/O, kept in memory where the
//! application asks for it.

pub mod backend;
pub mod guard;
pub mod history;
pub mod plugin;
