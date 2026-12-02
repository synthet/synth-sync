//! `synth-sync-tray`: runs the sync node for one device home with a Windows tray icon.
//!
//! The icon colour shows the state (green up to date, grey no peers, amber paths need
//! attention, red not syncing a share). The menu shows each share, opens share folders and the
//! log, syncs now, toggles start at logon, and quits. One instance per home (shared with
//! `synth-sync daemon`); starting it again only says it is running. Elsewhere, run
//! `synth-sync daemon`.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("synth-sync-tray is Windows-only; run `synth-sync daemon`");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    win::main()
}

#[cfg(windows)]
mod win {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use synth_cli::config::{DEFAULT_HOME, home_dir, load};
    use synth_cli::tray_state::{Level, Snapshot, tray_icon_rgba};
    use synth_cli::{instance, logon, run};
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, TrayIconBuilder, TrayIconEvent};
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MSG, MessageBoxW,
        PostQuitMessage, SW_SHOWNORMAL, SetTimer, TranslateMessage, WM_TIMER,
    };

    const LOG_MAX: u64 = 10 * 1024 * 1024;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn message_box(text: &str, error: bool) {
        let (t, title) = (wide(text), wide("Synth Sync"));
        let icon = if error {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                t.as_ptr(),
                title.as_ptr(),
                MB_OK | icon,
            )
        };
    }

    fn open(target: &Path) {
        let (verb, t) = (wide("open"), wide(&target.to_string_lossy()));
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                t.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
    }

    fn icon(level: Level) -> Icon {
        let (rgba, size) = tray_icon_rgba(level);
        Icon::from_rgba(rgba, size, size).expect("family tray icon")
    }

    /// Log to `<home>/synth-sync.log`, starting a new file (keeping one old one) past 10 MB.
    fn init_log(home: &Path) -> PathBuf {
        let path = home.join("synth-sync.log");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX) {
            let _ = std::fs::rename(&path, home.join("synth-sync.log.1"));
        }
        if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info".into()),
                )
                .with_ansi(false)
                .with_writer(Mutex::new(f))
                .init();
        }
        path
    }

    fn home_arg() -> PathBuf {
        let mut args = std::env::args().skip(1);
        let mut home = std::env::var("SYNTH_HOME").unwrap_or_else(|_| DEFAULT_HOME.into());
        while let Some(a) = args.next() {
            if a == "--home"
                && let Some(h) = args.next()
            {
                home = h;
            }
        }
        home_dir(&home)
    }

    pub fn main() -> std::process::ExitCode {
        use windows_sys::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let home = home_arg();
        match tray(&home) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(e) => {
                message_box(&format!("{e:#}"), true);
                std::process::ExitCode::from(1)
            }
        }
    }

    fn tray(home: &Path) -> anyhow::Result<()> {
        let Some(_instance) = instance::acquire(home)? else {
            message_box(
                &format!("Synth Sync is already running for {}.", home.display()),
                false,
            );
            return Ok(());
        };
        let log = init_log(home);
        let config = load(home)?;
        let runtime = tokio::runtime::Runtime::new()?;
        let state = Arc::new(Mutex::new(Snapshot {
            peers_configured: config.peers.len(),
            ..Default::default()
        }));
        // Start the node. A failure keeps the tray up, red, with the reason in the menu.
        let node = match runtime.block_on(run::start(home)) {
            Ok(r) => {
                let (node, cfg) = (r.node, r.config);
                let (n2, st) = (node.clone(), state.clone());
                runtime.spawn(async move {
                    loop {
                        let s = tokio::task::spawn_blocking({
                            let n = n2.clone();
                            let c = cfg.clone();
                            move || run::snapshot(&n, &c)
                        })
                        .await;
                        if let Ok(s) = s {
                            *st.lock().unwrap() = s;
                        }
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                });
                Some(node)
            }
            Err(e) => {
                tracing::error!("not syncing: {e:#}");
                state.lock().unwrap().error = Some(format!("{e:#}"));
                None
            }
        };

        let status = MenuItem::new("Synth Sync: starting...", false, None);
        let share_lines: Vec<MenuItem> = config
            .shares
            .iter()
            .map(|_| MenuItem::new("", false, None))
            .collect();
        let open_items: Vec<(MenuItem, PathBuf)> = config
            .shares
            .iter()
            .map(|s| {
                let name = s
                    .root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| s.root.display().to_string());
                (
                    MenuItem::new(format!("Open {name}"), true, None),
                    s.root.clone(),
                )
            })
            .collect();
        let sync_now = MenuItem::new("Sync now", node.is_some(), None);
        let open_log = MenuItem::new("Open log", true, None);
        let autostart = CheckMenuItem::new("Start at logon", true, logon::is_installed(home), None);
        let quit = MenuItem::new("Quit", true, None);
        let menu = Menu::new();
        menu.append(&status)?;
        menu.append(&PredefinedMenuItem::separator())?;
        for l in &share_lines {
            menu.append(l)?;
        }
        for (i, _) in &open_items {
            menu.append(i)?;
        }
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append_items(&[&sync_now, &open_log, &autostart])?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit)?;

        let mut level = state.lock().unwrap().level();
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Synth Sync")
            .with_icon(icon(level))
            .build()?;

        let refresh = |level: &mut Level| {
            let s = state.lock().unwrap().clone();
            status.set_text(s.menu_status());
            for (i, (item, sc)) in share_lines.iter().zip(&config.shares).enumerate() {
                item.set_text(s.share_line(i, &sc.root));
            }
            let _ = tray.set_tooltip(Some(s.tooltip()));
            let now = s.level();
            if now != *level {
                let _ = tray.set_icon(Some(icon(now)));
                *level = now;
            }
        };
        refresh(&mut level);
        unsafe { SetTimer(std::ptr::null_mut(), 0, 3000, None) };

        let mut msg: MSG = unsafe { std::mem::zeroed() };
        loop {
            if unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } <= 0 {
                break;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if msg.message == WM_TIMER {
                refresh(&mut level);
            }
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                if let TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } = ev
                    && let Some((_, root)) = open_items.first()
                {
                    open(root);
                }
            }
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                if let Some((_, root)) = open_items.iter().find(|(i, _)| ev.id == *i.id()) {
                    open(root);
                } else if ev.id == *sync_now.id() {
                    if let Some(n) = &node {
                        let n = n.clone();
                        runtime.spawn(async move {
                            if let Err(e) = n.scan_now().await {
                                tracing::warn!("sync now: {e:#}");
                            }
                            let _ = n.pull_now().await;
                        });
                    }
                } else if ev.id == *open_log.id() {
                    open(&log);
                } else if ev.id == *autostart.id() {
                    let res = if logon::is_installed(home) {
                        logon::uninstall(home).map(|_| ())
                    } else {
                        // Only an installed copy is registered (see `synth-sync install`).
                        logon::install(home, None, false).map(|_| ())
                    };
                    if let Err(e) = res {
                        message_box(&format!("Start at logon: {e:#}"), true);
                    }
                    autostart.set_checked(logon::is_installed(home));
                } else if ev.id == *quit.id() {
                    unsafe { PostQuitMessage(0) };
                }
            }
        }
        drop(tray);
        if let Some(n) = node {
            runtime.block_on(async {
                let _ = tokio::time::timeout(Duration::from_secs(5), n.shutdown()).await;
            });
        }
        tracing::info!("tray quit");
        Ok(())
    }
}
