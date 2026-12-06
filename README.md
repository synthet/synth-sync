# Synth Sync (Phase 1 spike)

Peer-to-peer folder synchronization with **no vendor infrastructure**: devices dial each other
by public key over QUIC ([Iroh](https://github.com/n0-computer/iroh)) at addresses you
configure. There is no discovery service, no relays (unless you add your own) and no telemetry.

> **Status: research spike.** It is not production-ready, has not had a security audit, and has
> not been tested on macOS or real NAT networks. On Windows 11 the test suite and a two-daemon
> loopback run pass; it has not run there as a long-lived service. It is meant to test the design in
> `specs/`, not to protect data you care about. Keep independent backups: sync is not backup.

## What works

- Bidirectional sync of files and directories among any number of devices. Changes propagate
  over multiple hops.
- Version vectors with deterministic conflict resolution. The losing version is always kept as
  `name.sync-conflict-<time>-<device>.ext`.
- Tombstones, so a device that was offline cannot resurrect deleted files.
- Block-level transfer (1 MiB BLAKE3 blocks). Unchanged blocks and renamed files come from
  local data, and interrupted downloads resume. Up to 8 blocks are requested at once, spread
  across every connected peer that has the file.
- Atomic installation (stage → verify → fsync → rename). Original modification times are kept.
- Read-write and read-only members. Read-only is enforced by the receiving devices.
  Receive-only devices keep their local edits as conflict copies.
- Strangers get nothing. Path traversal, symlink escapes and case-only name collisions are
  refused.
- Strict private mode, verified by a network-namespace + strace test (`scripts/e2e-lan.sh`).
- Scan safety: a missing or unmounted share folder, an unreadable directory or a locked file
  is never mistaken for a deletion ([S-SM-4], [S-SM-5]).
- Ignore patterns with defaults for OS clutter and Resilio leftovers (`synth-sync share ignore`).
- Versions area: files that sync deletes or replaces are kept in `.synth/versions/` for 30 days.
- Mass-deletion guard: a peer that would delete most of a share is held until
  `synth-sync share accept-deletes`.
- `secret.key` is owner-only (Windows ACL / Unix 0600); the daemon refuses a readable key.
- Windows tray app (`synth-sync-tray`) that runs the node, with start at logon.

## Layout

| Path | Purpose |
|---|---|
| `specs/sync-semantics.md` | Normative sync rules (`[S-…]` tags cited by the tests) |
| `specs/transport-scorecard.md` | Measured Iroh vs rust-libp2p comparison |
| `specs/resilio-replacement-plan.md` | Plan for replacing a Resilio Sync deployment |
| `crates/synth-core` | IDs, version vectors, paths, reconciliation, wire protocol (pure, property-tested) |
| `crates/synth-store` | SQLite (WAL, `synchronous=FULL`) index |
| `crates/synth-fs` | Walking, hashing, safe path resolution, atomic install |
| `crates/synth-transport` | `Transport` trait + in-memory test transport |
| `crates/synth-engine` | The node: scan, index exchange, pull, serve |
| `crates/synth-transport-iroh` | Iroh transport (no discovery, no relays by default) |
| `crates/synth-cli` | `synth-sync` CLI and `synth-sync-tray` (Windows tray app) |
| `benchmarks/transport-bench` | Standalone Iroh vs libp2p loopback benchmark |
| `scripts/` | End-to-end, strace analysis and license inventory scripts |

## Try it (two devices on one LAN)

```bash
cargo build --release
```

On device A:

```bash
./target/release/synth-sync --home ~/.synth-a init --name laptop --listen 0.0.0.0:22000
./target/release/synth-sync --home ~/.synth-a share create ~/Photos   # prints SHARE_ID
```

On device B:

```bash
./target/release/synth-sync --home ~/.synth-b init --name nas --listen 0.0.0.0:22000
./target/release/synth-sync --home ~/.synth-b share join SHARE_ID /srv/photos
./target/release/synth-sync --home ~/.synth-b peer add DEVICE_A_ID --addr 192.168.1.10:22000 --share SHARE_ID
```

Back on A, add B (`--role ro` makes it a read-only member):

```bash
./target/release/synth-sync --home ~/.synth-a peer add DEVICE_B_ID --addr 192.168.1.20:22000 --share SHARE_ID
```

Run the daemon on both devices:

```bash
./target/release/synth-sync --home ~/.synth-a daemon --status-every 10
```

## Tray app (Windows)

`synth-sync-tray --home <home>` runs the node with a notification-area icon instead of a
console. A status dot on the icon shows the state: none when up to date, grey waiting for peers,
amber some paths need attention, red not syncing a share (folder missing, deletions held, or the
node could not start). The menu lists each share, opens share folders and the log (`<home>/synth-sync.log`),
syncs now, toggles **Start at logon**, and quits. One process per home: the tray and
`synth-sync daemon` refuse to run for a home the other already runs.

```bash
synth-sync --home <home> install --start     # copy to %LOCALAPPDATA%\Programs\synth-sync, start at logon
synth-sync --home <home> autostart status
synth-sync --home <home> autostart uninstall
```

`install` copies both programs into the per-user Programs folder (a running tray is renamed
aside, so upgrades work), writes the Synth Sync icon there, creates a **Synth Sync** desktop
shortcut that starts the tray (`--no-shortcut` skips it), and registers a per-user logon task for
the installed tray; no admin rights are needed. Start at logon is only registered for an installed copy, never for a build or
download folder (`autostart install --exe <path>` overrides this deliberately).

Run `install` on each PC yourself. Do not register the task on another PC through remote
PowerShell: Microsoft Defender's behaviour monitoring treats that as malware persistence. In
testing, it quarantined an unsigned tray that was set up that way, while the same tray
registered locally was left alone. If Defender flags a build you trust, report it at
<https://aka.ms/wdsi> rather than adding exclusions.

Windows 11 puts new tray icons in the overflow (^) at first; drag it onto the taskbar to keep it
visible.

The icon is the Synth app-icon family mark for Synth Sync (two arrows round a loop on the dark
plate). Masters are in `assets/icons/` (`mark.svg`, `mark-32.svg`, `mark-16.svg`); `assets/icons/out/`
holds the rendered set from the family renderer. The executables embed `app.ico`; the tray adds a
status dot (grey waiting for peers, amber attention, red not syncing) and shows the plain mark when
everything is up to date.

## Tests

```bash
cargo test --workspace
```

```bash
scripts/e2e-lan.sh
```

The second command needs `unshare` and `strace`. It runs two daemons in a namespace with no
internet and fails if any non-loopback destination is contacted.

## Known limitations (deliberate for the spike)

- Static membership in local config; the signed membership log (spec 7.1) is not implemented.
- Full index resend on every connect; no persisted per-peer acknowledgements.
- Tombstones are never garbage-collected.
- About 2.0–2.3 Gbit/s end to end on loopback for one large file (see scorecard). The rest of the
  time goes to the final whole-file hash and fsync, which are kept on purpose.
- No filesystem watcher yet (periodic scan only, 10 s by default), no local API.
- The symlink-safety check is check-then-use (spec [S-PA-2] lists the `openat2` follow-up).

## License

Apache-2.0 OR MIT.
