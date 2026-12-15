//! `synth-sync` command-line interface (Phase 1 spike).
use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use synth_core::{DeviceId, ShareId};
use synth_engine::{Member, Role, ShareConfig};
use synth_transport::PeerAddr;
use synth_transport_iroh::{device_id_for, generate_secret};

use synth_cli::config::{FileConfig, abs, default_scan, home_dir, load, save};
use synth_cli::{instance, keyacl, run};

#[derive(Parser)]
#[command(
    name = "synth-sync",
    version,
    about = "Peer-to-peer folder sync with no vendor infrastructure"
)]
struct Cli {
    /// Directory holding this device's key, config and index.
    #[arg(
        long,
        global = true,
        env = "SYNTH_HOME",
        default_value = synth_cli::config::DEFAULT_HOME
    )]
    home: String,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a device identity and config.
    Init {
        #[arg(long)]
        name: String,
        /// Socket(s) to listen on, e.g. 0.0.0.0:22000. Default: all interfaces, random port.
        #[arg(long)]
        listen: Vec<SocketAddr>,
    },
    /// Print this device's ID.
    Id,
    #[command(subcommand)]
    Share(ShareCmd),
    #[command(subcommand)]
    Peer(PeerCmd),
    #[command(subcommand)]
    Key(KeyCmd),
    /// Copy synth-sync and synth-sync-tray into the per-user Programs folder and register the
    /// tray to start at logon from there (Windows). Run it on each PC itself, never remotely.
    Install {
        /// Also start the tray now.
        #[arg(long)]
        start: bool,
        /// Do not create the "Synth Sync" desktop shortcut.
        #[arg(long)]
        no_shortcut: bool,
        /// Do not give the share folders the folder icon with the Synth Sync badge.
        #[arg(long)]
        no_folder_icon: bool,
        /// Only update the programs, icons and shortcut; leave start at logon as it is.
        #[arg(long)]
        no_autostart: bool,
    },
    /// Start the tray app (which runs the sync node) at logon (Windows).
    #[command(subcommand)]
    Autostart(AutostartCmd),
    /// Configure a user-operated relay (self-hosted iroh-relay URL).
    RelayAdd { url: String },
    /// Run the sync daemon in the foreground.
    Daemon {
        /// Print a status line every N seconds (0 = never).
        #[arg(long, default_value_t = 0)]
        status_every: u64,
    },
    /// Print index status (works while the daemon runs).
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Print a manifest of a folder, to compare copies across devices: one line per regular file,
    /// `path<TAB>size<TAB>blake3`, sorted by the path's UTF-8 bytes, with LF line endings. Skips
    /// `.synth` and the built-in ignore patterns, plus the share's own with `--share`. Conflict
    /// copies (`*.sync-conflict-*`) are listed, and summarised on stderr.
    Manifest {
        dir: PathBuf,
        /// Also apply this share's ignore patterns, from this device's config.
        #[arg(long)]
        share: Option<String>,
        /// Exit with code 3 when the folder holds conflict copies.
        #[arg(long)]
        fail_on_conflicts: bool,
    },
}

#[derive(Subcommand)]
enum ShareCmd {
    /// Create a new share for a local folder; prints the share ID.
    Create {
        path: PathBuf,
    },
    /// Add an existing share (by ID) on this device.
    Join {
        id: String,
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = RoleArg::Rw)]
        role: RoleArg,
    },
    List,
    /// Let deletions held by the mass-deletion guard proceed ([S-TB-6]). Check the other
    /// devices first: this deletes the files here too (they stay in the versions area).
    AcceptDeletes {
        id: String,
    },
    /// Add ignore patterns to a share (see `specs/sync-semantics.md` [S-IG-2] for the syntax).
    /// Built-in defaults always apply. Restart the daemon to pick up changes.
    Ignore {
        id: String,
        #[arg(required = true)]
        patterns: Vec<String>,
    },
}

#[derive(Subcommand)]
enum AutostartCmd {
    /// Register a per-user logon task for synth-sync-tray (no admin rights needed).
    Install {
        /// The tray executable; defaults to synth-sync-tray next to this program.
        #[arg(long)]
        exe: Option<PathBuf>,
        /// Also start it now.
        #[arg(long)]
        start: bool,
    },
    Uninstall,
    Status,
}

#[derive(Subcommand)]
enum KeyCmd {
    /// Restrict secret.key to this user (Windows: plus SYSTEM and Administrators).
    Protect,
}

#[derive(Subcommand)]
enum PeerCmd {
    /// Add a peer device and give it access to a share.
    Add {
        id: String,
        /// Where the peer can be reached: IP:port, or host:port (e.g. pc.lan:47910), which is
        /// resolved at every dial so a changed DHCP address is still found. Repeatable.
        #[arg(long)]
        addr: Vec<String>,
        #[arg(long)]
        share: String,
        #[arg(long, value_enum, default_value_t = RoleArg::Rw)]
        role: RoleArg,
    },
    List,
}

#[derive(Clone, Copy, ValueEnum)]
enum RoleArg {
    Rw,
    Ro,
}
impl From<RoleArg> for Role {
    fn from(r: RoleArg) -> Role {
        match r {
            RoleArg::Rw => Role::ReadWrite,
            RoleArg::Ro => Role::ReadOnly,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let home = home_dir(&cli.home);
    match cli.cmd {
        Cmd::Init { name, listen } => {
            if home.join("secret.key").exists() {
                bail!("{} is already initialised", home.display());
            }
            std::fs::create_dir_all(&home)?;
            let secret = generate_secret();
            let key = home.join("secret.key");
            std::fs::write(&key, hex::encode(secret))?;
            keyacl::restrict(&key)?;
            keyacl::verify(&key)?;
            let id = device_id_for(&secret);
            save(
                &home,
                &FileConfig {
                    name,
                    device_id: id,
                    listen,
                    relays: vec![],
                    shares: vec![],
                    peers: vec![],
                    scan_interval_secs: default_scan(),
                },
            )?;
            println!("{id}");
        }
        Cmd::Id => println!("{}", load(&home)?.device_id),
        Cmd::Install {
            start,
            no_shortcut,
            no_folder_icon,
            no_autostart,
        } => {
            let dir = synth_cli::logon::install_dir()
                .ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA is not set"))?;
            let src = std::env::current_exe()?
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| anyhow::anyhow!("cannot locate this executable's folder"))?;
            for f in synth_cli::logon::install_files(&src, &dir)? {
                println!("installed {}", f.display());
            }
            let tray = dir.join(synth_cli::logon::PROGRAMS[1]);
            let icon = dir.join("synth-sync.ico");
            std::fs::write(&icon, synth_cli::tray_state::APP_ICO)?;
            println!("installed {}", icon.display());
            if !no_shortcut {
                let lnk = synth_cli::shortcut::desktop_dir()?.join("Synth Sync.lnk");
                let home_abs = std::path::absolute(&home)?;
                synth_cli::shortcut::create(
                    &lnk,
                    &tray,
                    &format!("--home \"{}\"", home_abs.display()),
                    &icon,
                    &dir,
                )?;
                println!("desktop shortcut {}", lnk.display());
            }
            if cfg!(windows) && !no_folder_icon && home.join("config.json").exists() {
                // Cosmetic, so a failure is reported and the install goes on.
                let folder_icon = dir.join(synth_cli::folder_icon::ICON_FILE);
                match synth_cli::folder_icon::compose(&icon, &folder_icon) {
                    Ok(()) => {
                        for s in load(&home)?.shares {
                            match synth_cli::folder_icon::apply(&s.root, &folder_icon) {
                                Ok(()) => println!("folder icon {}", s.root.display()),
                                Err(e) => {
                                    eprintln!("folder icon {}: not set: {e:#}", s.root.display())
                                }
                            }
                        }
                    }
                    Err(e) => eprintln!("folder icon: not created: {e:#}"),
                }
            }
            if no_autostart {
                println!("start at logon: left unchanged");
            } else {
                println!(
                    "start at logon: {}",
                    synth_cli::logon::install(&home, Some(tray), start)?
                );
            }
        }
        Cmd::Autostart(AutostartCmd::Install { exe, start }) => {
            println!(
                "installed {}",
                synth_cli::logon::install(&home, exe, start)?
            );
        }
        Cmd::Autostart(AutostartCmd::Uninstall) => {
            println!("removed {}", synth_cli::logon::uninstall(&home)?);
        }
        Cmd::Autostart(AutostartCmd::Status) => {
            let name = synth_cli::logon::task_name(&home);
            let on = synth_cli::logon::is_installed(&home);
            println!("{name}: {}", if on { "installed" } else { "not installed" });
        }
        Cmd::Key(KeyCmd::Protect) => {
            let key = home.join("secret.key");
            keyacl::restrict(&key)?;
            keyacl::verify(&key)?;
            println!("{} restricted", key.display());
        }
        Cmd::Share(ShareCmd::Create { path }) => {
            let mut c = load(&home)?;
            let id = ShareId::random();
            c.shares.push(ShareConfig {
                id,
                root: abs(&path)?,
                members: vec![],
                self_role: Role::ReadWrite,
                case_insensitive: None,
                ignore: vec![],
                keep_versions_days: 30,
                max_delete_percent: 50,
            });
            save(&home, &c)?;
            println!("{id}");
        }
        Cmd::Share(ShareCmd::Join { id, path, role }) => {
            let mut c = load(&home)?;
            let id: ShareId = id.parse()?;
            if c.shares.iter().any(|s| s.id == id) {
                bail!("share {id} already configured");
            }
            c.shares.push(ShareConfig {
                id,
                root: abs(&path)?,
                members: vec![],
                self_role: role.into(),
                case_insensitive: None,
                ignore: vec![],
                keep_versions_days: 30,
                max_delete_percent: 50,
            });
            save(&home, &c)?;
        }
        Cmd::Share(ShareCmd::List) => {
            for s in load(&home)?.shares {
                println!(
                    "{}  {}  {:?}  members={}  ignore={:?}",
                    s.id,
                    s.root.display(),
                    s.self_role,
                    s.members.len(),
                    s.ignore
                );
            }
        }
        Cmd::Share(ShareCmd::AcceptDeletes { id }) => {
            let id: ShareId = id.parse()?;
            let store = synth_store::Store::open(&home.join("index.db"))?;
            synth_engine::accept_held_deletes(&store, &id)?;
            println!("accepted; the running daemon applies the deletions on its next pull pass");
        }
        Cmd::Share(ShareCmd::Ignore { id, patterns }) => {
            let mut c = load(&home)?;
            let id: ShareId = id.parse()?;
            synth_core::IgnoreSet::new(patterns.iter().map(String::as_str))
                .map_err(anyhow::Error::msg)?;
            let s = c
                .shares
                .iter_mut()
                .find(|s| s.id == id)
                .ok_or_else(|| anyhow::anyhow!("unknown share {id}"))?;
            for p in patterns {
                if !s.ignore.contains(&p) {
                    s.ignore.push(p);
                }
            }
            save(&home, &c)?;
        }
        Cmd::Peer(PeerCmd::Add {
            id,
            addr,
            share,
            role,
        }) => {
            let mut c = load(&home)?;
            let dev: DeviceId = id.parse()?;
            let share: ShareId = share.parse()?;
            let s = c
                .shares
                .iter_mut()
                .find(|s| s.id == share)
                .ok_or_else(|| anyhow::anyhow!("unknown share {share}"))?;
            s.members.retain(|m| m.device != dev);
            s.members.push(Member {
                device: dev,
                role: role.into(),
            });
            let (addrs, hosts) = synth_cli::config::split_peer_addrs(&addr)?;
            match c.peers.iter_mut().find(|p| p.id == dev) {
                Some(p) => {
                    for a in addrs {
                        if !p.addrs.contains(&a) {
                            p.addrs.push(a);
                        }
                    }
                    for h in hosts {
                        if !p.hosts.contains(&h) {
                            p.hosts.push(h);
                        }
                    }
                }
                None => c.peers.push(PeerAddr {
                    id: dev,
                    addrs,
                    hosts,
                }),
            }
            save(&home, &c)?;
        }
        Cmd::Peer(PeerCmd::List) => {
            for p in load(&home)?.peers {
                println!("{}  {:?}  {:?}", p.id, p.addrs, p.hosts);
            }
        }
        Cmd::RelayAdd { url } => {
            let mut c = load(&home)?;
            if !c.relays.contains(&url) {
                c.relays.push(url);
            }
            save(&home, &c)?;
        }
        Cmd::Daemon { status_every } => daemon(&home, status_every).await?,
        Cmd::Status { json } => status(&home, json)?,
        Cmd::Manifest {
            dir,
            share,
            fail_on_conflicts,
        } => {
            let conflicts = manifest(&home, &dir, share.as_deref())?;
            if fail_on_conflicts && conflicts > 0 {
                std::process::exit(EXIT_CONFLICTS);
            }
        }
    }
    Ok(())
}

async fn daemon(home: &Path, status_every: u64) -> Result<()> {
    let Some(_instance) = instance::acquire(home)? else {
        bail!(
            "synth-sync is already running for {} (daemon or tray)",
            home.display()
        );
    };
    let run::Running {
        node, config: c, ..
    } = run::start(home).await?;
    let mut tick = tokio::time::interval(Duration::from_secs(status_every.max(1)));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tick.tick(), if status_every > 0 => {
                for s in &c.shares {
                    let n = node.entries(&s.id)?.iter().filter(|e| !e.deleted).count();
                    tracing::info!(share = %s.id, live_entries = n, peers = ?node.connected_peers(), "status");
                }
            }
        }
    }
    tracing::info!("shutting down");
    node.shutdown().await;
    Ok(())
}

fn status(home: &Path, json: bool) -> Result<()> {
    let c = load(home)?;
    let store = synth_store::Store::open(&home.join("index.db"))?;
    let mut out = Vec::new();
    for s in &c.shares {
        let entries = store.list(&s.id)?;
        let live: Vec<_> = entries.iter().filter(|e| !e.deleted).collect();
        let bytes: u64 = live.iter().map(|e| e.size).sum();
        let blocked = store.blocked(&s.id)?;
        let problems = store.local_problems(&s.id)?;
        let detached = synth_fs::check_share_root(&s.root)
            .err()
            .map(|e| format!("{e:#}"));
        out.push(serde_json::json!({
            "share": s.id.to_string(), "root": s.root, "role": format!("{:?}", s.self_role),
            "attached": detached.is_none(), "detached": detached,
            "live_entries": live.len(), "tombstones": entries.len() - live.len(), "bytes": bytes,
            "blocked": blocked, "problems": problems,
            "held_deletes": synth_engine::held_reason(&store, &s.id)?,
        }));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        for o in out {
            println!(
                "{} {} attached={} live={} tombstones={} bytes={} blocked={} problems={}",
                o["share"],
                o["root"],
                o["attached"],
                o["live_entries"],
                o["tombstones"],
                o["bytes"],
                o["blocked"],
                o["problems"]
            );
            if let Some(why) = o["detached"].as_str() {
                println!("  detached: {why}");
            }
            if let Some(why) = o["held_deletes"].as_str() {
                println!("  held: {why}");
            }
        }
    }
    Ok(())
}

/// Exit code of `manifest --fail-on-conflicts` when conflict copies exist. Clap already uses 2
/// for usage errors.
const EXIT_CONFLICTS: i32 = 3;

/// Writes the manifest of `dir` to stdout and returns the number of conflict copies in it.
fn manifest(home: &Path, dir: &Path, share: Option<&str>) -> Result<usize> {
    use std::io::Write;
    let patterns = match share {
        Some(id) => {
            let id: ShareId = id.parse()?;
            load(home)?
                .shares
                .into_iter()
                .find(|s| s.id == id)
                .ok_or_else(|| anyhow::anyhow!("unknown share {id}"))?
                .ignore
        }
        None => vec![],
    };
    let ignore = synth_core::IgnoreSet::with_defaults(patterns.iter().map(String::as_str))
        .map_err(anyhow::Error::msg)?;
    let (items, skipped) = synth_fs::walk(dir, &ignore)?;
    let mut files: Vec<_> = items
        .into_iter()
        .filter(|i| matches!(i.kind, synth_core::EntryKind::File))
        .collect();
    files.sort_by(|a, b| a.path.as_str().as_bytes().cmp(b.path.as_str().as_bytes()));
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let (mut conflicts, mut unreadable) = (Vec::new(), Vec::new());
    for f in &files {
        let hashed = synth_fs::safe_target(dir, &f.path).and_then(|p| synth_fs::hash_file(&p));
        let (size, hash, _) = match hashed {
            Ok(h) => h,
            Err(e) => {
                unreadable.push(format!("{}: {e:#}", f.path));
                continue;
            }
        };
        writeln!(
            out,
            "{}\t{size}\t{}",
            manifest_escape(f.path.as_str()),
            hex::encode(hash)
        )?;
        if f.path.file_name().contains(".sync-conflict-") {
            conflicts.push(f.path.to_string());
        }
    }
    out.flush()?;
    drop(out);
    for s in &skipped {
        eprintln!("skipped {}: {}", s.path.display(), s.reason);
    }
    for u in &unreadable {
        eprintln!("not listed, unreadable: {u}");
    }
    if !conflicts.is_empty() {
        let n = conflicts.len();
        eprintln!("{n} conflict cop{}:", if n == 1 { "y" } else { "ies" });
        for c in &conflicts {
            eprintln!("  {c}");
        }
    }
    Ok(conflicts.len())
}

/// Keep one file per line: escape the characters that would break the `path<TAB>...` format.
/// Windows names never contain them; Linux names can.
fn manifest_escape(p: &str) -> std::borrow::Cow<'_, str> {
    if !p.contains(['\\', '\t', '\n', '\r']) {
        return p.into();
    }
    let mut s = String::with_capacity(p.len() + 4);
    for c in p.chars() {
        match c {
            '\\' => s.push_str("\\\\"),
            '\t' => s.push_str("\\t"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            c => s.push(c),
        }
    }
    s.into()
}

#[cfg(test)]
mod tests {
    use super::manifest_escape;

    #[test]
    fn manifest_escape_keeps_one_line_per_file() {
        assert_eq!(manifest_escape("a/b c/\u{e9}.txt"), "a/b c/\u{e9}.txt");
        assert_eq!(manifest_escape("a\tb\nc\rd\\e"), "a\\tb\\nc\\rd\\\\e");
    }
}
