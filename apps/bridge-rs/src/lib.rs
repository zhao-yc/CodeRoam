mod assistant_images;
mod cli;
mod paired;
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
mod desktop_ipc;
pub mod discovery;
pub mod file_report;
pub mod instance_registry;
#[cfg(any(windows, test))]
mod ipc_router;
pub mod journal;
#[cfg(windows)]
mod live_bridge;
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
mod live_session;
pub mod relay;
pub mod request_fingerprint;
pub mod runtime_lock;
pub mod thread_index;
pub mod thread_reader;
#[cfg(windows)]
pub mod windows_session;
pub mod worker;
