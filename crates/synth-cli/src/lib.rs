//! Shared by the `synth-sync` CLI and the `synth-sync-tray` app: device home and config,
//! node startup, key protection, single instance per home, autostart, tray status and the
//! size-capped log file.
pub mod config;
pub mod folder_icon;
pub mod instance;
pub mod keyacl;
pub mod logfile;
pub mod logon;
pub mod run;
pub mod shortcut;
pub mod tray_state;
