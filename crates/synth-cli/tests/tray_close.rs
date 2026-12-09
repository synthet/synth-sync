//! The tray exits cleanly on a normal close request (`taskkill` without `/F`), as it must at
//! logoff [af-zjuvd].
#![cfg(windows)]
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const CLI: &str = env!("CARGO_BIN_EXE_synth-sync");
const TRAY: &str = env!("CARGO_BIN_EXE_synth-sync-tray");

fn log(home: &Path) -> String {
    std::fs::read_to_string(home.join("synth-sync.log")).unwrap_or_default()
}

/// Wait up to `secs` for `f`.
fn within(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Kills the tray if the test fails before it exits, so the fixture can be deleted.
struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the tray on a fresh home (with `env`), sends it a normal close request and checks
/// that it exits cleanly within 10 s.
fn close_cleanly(env: &[(&str, &str)]) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let init = Command::new(CLI)
        .arg("--home")
        .arg(&home)
        .args(["init", "--name", "close-test", "--listen", "127.0.0.1:0"])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");

    let mut tray = Reap(
        Command::new(TRAY)
            .arg("--home")
            .arg(&home)
            .envs(env.iter().copied())
            .spawn()
            .unwrap(),
    );
    assert!(
        within(30, || log(&home).contains("tray ready")),
        "tray did not start: {}",
        log(&home)
    );
    let pid = tray.0.id().to_string();
    let kill = Command::new("taskkill")
        .args(["/PID", &pid])
        .output()
        .unwrap();
    assert!(kill.status.success(), "{kill:?}");

    assert!(
        within(10, || tray.0.try_wait().unwrap().is_some()),
        "tray still running 10 s after a normal close request: {}",
        log(&home)
    );
    assert!(tray.0.try_wait().unwrap().unwrap().success());
    assert!(log(&home).contains("tray quit"), "{}", log(&home));
}

#[test]
fn the_tray_quits_cleanly_on_a_normal_close_request() {
    close_cleanly(&[]);
}

/// [af-imqfv] A background task that never finishes doesn't hold the exit up: the runtime gets a
/// bounded shutdown. The stall hook exists only in debug builds.
#[cfg(debug_assertions)]
#[test]
fn the_tray_exit_is_bounded_when_background_work_is_stuck() {
    close_cleanly(&[("SYNTH_TRAY_TEST_STALL_EXIT", "1")]);
}
