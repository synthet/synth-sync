//! Shared by the `synth-sync` CLI and the `synth-sync-tray` app: device home and config,
//! node startup, key protection, single instance per home, autostart and tray status.
pub mod config;
pub mod instance;
pub mod keyacl;
pub mod logon;
pub mod run;
pub mod shortcut;
pub mod tray_state;
