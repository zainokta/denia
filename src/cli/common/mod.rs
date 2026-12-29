pub mod config_writer;
pub mod deps;
pub mod io;
pub mod paths;
pub mod platform;
pub mod privilege;
pub mod provision;
pub mod secrets;
pub mod systemd;
pub mod zot;

pub use paths::InstallContext;
pub use privilege::{detect_install_user, require_root};
