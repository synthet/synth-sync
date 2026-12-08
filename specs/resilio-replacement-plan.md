# Plan: replace a Resilio Sync deployment with Synth Sync

**Status:** Draft 1 · 2026-11-29, status lines updated 2026-12-07 · Owner: repository maintainer
**Scope:** One existing Resilio Sync share, replicated read-write among three Windows 11 PCs
(two desktops, A and B, and one laptop, C). It holds a few GB in a few thousand files, and
other tools on those PCs depend on its folder path. Rule tags refer to
[`sync-semantics.md`](sync-semantics.md).

## 1. Goal

Synth Sync is "done" for this deployment when every point below holds:

1. It runs unattended on A, B and C from logon, with Resilio Sync stopped and its autostart
   disabled.
2. An edit on any device reaches the others in under 10 s on the LAN, and within one
   reconnect of the laptop rejoining.
3. No data has been lost over a 14-day run: every file deleted or replaced by sync is
   recoverable from the versions area (§4, P1.1).
4. The share folder keeps its path on every device, so tools that hard-code it keep working.
5. Rolling back to Resilio takes under 15 minutes (§8).

## 2. What Resilio provides today, and the gap

| Used today | Synth Sync status | Plan item |
|---|---|---|
| Three-device read-write mesh, one share | Works (static membership) | — |
| Encrypted transport, device authentication | Works (QUIC/TLS, Ed25519 device keys) | — |
| No third-party data path | Works: private mode by default | — |
| Ignore list (`.sync/IgnoreList`) | **Done this session** ([S-IG-*]) | — |
| Windows paths, case-insensitive NTFS | **Fixed this session** ([S-PA-3]) | — |
| Locked/unreadable files, unplugged drives | **Fixed this session** ([S-SM-4], [S-SM-5]) | — |
| Archive of deleted/replaced files (`.sync/Archive`) | **Done**: versions area ([S-TB-5]) | P1.1 |
| Runs in background at logon | **Done**: tray app, start at logon | P2.1 |
| Near-real-time propagation | **Done**: watcher, periodic scan as safety net | P2.3 |
| Reaching the laptop off the home LAN | **Undecided**: configured `IP:port` or `host:port` only | P2.4 |
| Status at a glance | **Done**: tray status dot; scan problems in `status --json` | P1.2 |

## 3. Files and areas to touch

| Area | Files |
|---|---|
| Versions area | `crates/synth-fs/src/lib.rs` (move-aside helper), `crates/synth-engine/src/pull.rs` (call sites in `apply` and `mismatch`, hourly retention sweep calling `synth_fs::sweep_versions`) |
| Scan problems in status | `crates/synth-store/src/lib.rs` (`local_problems` table), `crates/synth-engine/src/scan.rs`, `crates/synth-cli/src/main.rs` (`status`) |
| Key protection | `crates/synth-cli/src/main.rs` (`init`) |
| Service / autostart | `crates/synth-cli/src/bin/synth-sync-tray.rs`, `logon.rs` (`install`, `autostart install|uninstall|status`), `logfile.rs` (log rotation) |
| Watcher | `crates/synth-engine/src/fswatch.rs` (`notify` crate, wakes the scan loop) |
| Reachability | `crates/synth-transport-iroh/src/lib.rs` only if a relay or LAN discovery is chosen |
| Docs | `README.md`, `specs/sync-semantics.md` |

## 4. Approach

### Phase 0: Windows baseline (done 2026-11-29)

- The test suite compiles and passes on Windows; symlink tests use directory junctions there.
- Fixed: case-insensitive filesystems recorded phantom entries for a second spelling, and
  ancestor-only case collisions were not detected ([S-PA-3]).
- Fixed: a missing share root, an unreadable directory or a locked file could tombstone files
  on every peer, or abort the scan ([S-SM-4], [S-SM-5]).
- Added: ignore patterns and defaults ([S-IG-*]); `share ignore` command.
- CLI: `~` resolves through `USERPROFILE` when `HOME` is unset; config stores plain
  `C:\...` paths rather than `\\?\C:\...`.
- A two-daemon run over Iroh on loopback, with spaces in the share paths, synced a 3 MB file,
  a two-way edit and a delete, and kept ignored files local.

### Phase 0.5: throwaway test share on all three devices (no real data)

Build or copy the binary to A, B and C, create a new **empty** share in a fresh folder on each,
put test files in it, and run the daemon in the foreground. This settles what loopback cannot:
the build on each PC, the listen port and firewall rule, LAN addresses, and whether the laptop
reaches the desktops (§9 Q1). Any problem here costs nothing, because no real file is involved.
Exit: an edit on each device reaches the other two, and a laptop sleep/wake cycle resyncs.

### Phase 1: must have before any real data (blocks the trial)

*Status 2026-11-29: P1.1–P1.4 implemented and tested ([S-TB-5], [S-SM-5] reporting, key ACL,
[S-TB-6]). Phase 0.5 ran between two of the three devices on the LAN: two-way sync, a 5 MB
file with matching hash, edits in about 10 s (the scan interval).*

- **P1.1 Versions area ([S-TB-5]).** Before sync deletes or overwrites a local file (remote
  tombstone, remote newer version, receive-only revert), move it to
  `.synth/versions/<path>~<YYYYMMDD-HHMMSS>` instead of unlinking it. Retention defaults to
  30 days and a sweep runs hourly. `.synth/` is never synced ([S-CT-6]), so each device keeps
  its own history. *Risky:* the move must be same-volume (`rename`), and it must happen before
  `install_file`'s rename so an interrupted install never loses the old file.
- **P1.2 Scan problems in status.** Persist the paths that [S-SM-5] skipped or marked uncertain,
  with their reason, and clear them when a later scan reads them. Show them, and whether the
  share is detached ([S-SM-4]), in `status` and `status --json`.
- **P1.3 `secret.key` ACL on Windows.** On `init`, restrict the key file to the current
  user, SYSTEM and Administrators, then verify the ACL before the daemon starts; refuse if
  anyone else can read it.
- **P1.4 Index sanity limit.** Refuse to apply an incoming batch that would tombstone more than
  a configurable share of live files (default 50%) without an operator's `share accept-deletes`. This is
  the network-side twin of [S-SM-4].

### Phase 2: operations (blocks cutover)

- **P2.1 Autostart.** *(Done 2026-11-29 as the `synth-sync-tray` app plus `synth-sync install` and
  `synth-sync autostart`, following the owner's other tray tools; log rotation done 2026-12-06.)*
  `synth-sync install` copies the programs to the per-user Programs folder and registers a
  per-user logon task for the tray, rather than a Windows service. The task runs as the user who
  owns the share, so file ACLs and profile paths behave as they do for Resilio. The tray writes
  `<home>/synth-sync.log` and rotates it at 10 MB while it runs, keeping one old file.
- **P2.2 Firewall.** *(Documented 2026-12-07 in the README, "Firewall (Windows)".)* One inbound
  UDP rule for the listen port, Private profile only. Adding it needs administrator rights and
  stays a manual step.
- **P2.3 Watcher.** *(Done 2026-11-29: a change on one PC reached another in 1.7 s.)* `ReadDirectoryChangesW` via `notify`, waking the scan loop
  (events during a scan coalesce into one pending scan); the periodic full scan stays as the safety net ([S-SM-2]). Later, rescan
  only the touched paths.
- **P2.4 Reachability (decision needed, §9 Q1).** The options, in order of preference:
  (a) if the PCs already share an overlay VPN (WireGuard or similar), add each peer's overlay
  address as a second `--addr` (README, "A second address"; tested by
  `dials_alternate_addresses`); no code change, still private mode. (b) Otherwise run one
  self-hosted `iroh-relay` on a machine the owner controls and add it with `relay-add`.
  (c) LAN discovery via mDNS only reduces manual address upkeep; it does not help off-LAN.
- **P2.5 Reconnect behaviour.** *(Done 2026-11-29 as QUIC keep-alive 2 s / idle timeout 6 s:
  a restarted peer is connected again in about 7 s, previously about 15 s of rejected dials.
  Per-peer exponential backoff capped at 10 s, and a re-dial on wake from sleep, done
  2026-12-06 ([S-IX-5], [S-IX-6]). A re-dial when this device's interface addresses change
  (checked every 2 s), and a backoff reset only once the control handshake completes, done
  2026-12-08 ([S-IX-5], [S-IX-6]).)*
  Exponential backoff per peer, and a fast re-dial on network-change events, so the laptop
  resumes quickly after sleep or a Wi-Fi change.

### Phase 3: trial (≥ 7 days, Resilio still authoritative)

1. On each PC, make a trial copy of the share outside the Resilio folder (`robocopy /MIR`,
   excluding `.sync`). Run Synth Sync on the three trial copies only.
2. Each day, edit, rename and delete test files under a `trial/` subfolder on every device,
   including concurrent edits. Compare a BLAKE3 manifest of the trial copies across devices
   with `synth-sync manifest` (README, "Compare copies"), and check that no unexpected
   `*.sync-conflict-*` files appear (`--fail-on-conflicts`).
3. Exit criteria: identical manifests, no unexplained conflicts or blocked paths, the versions
   area holding every replaced file, and the laptop resyncing after sleep and network changes.

### Phase 4: cutover (owner performs it, one device at a time)

1. Stop Resilio on all three devices and disable its autostart. Leave it installed.
2. Confirm the three real share folders are identical (`synth-sync manifest`, as in Phase 3). Resolve any
   difference by hand first.
3. On each device run `share join` (A: `share create`) on the **existing** share path, add the
   peers, then `synth-sync install` on that device (never remotely; see the README). Identical
   content converges with no transfer and no
   conflicts: identical first scans merge by [S-RC-1]
   (`identical_seed_converges_without_transfer_or_conflicts`).
4. The share's root-level rules must allow the new `.synth/` directory. It stays local and is
   never synced. `.sync/` stays on disk, ignored by default, until rollback is no longer
   needed.
5. Watch `status --json` on all three for 24 h, then continue the 14-day observation of §1.

### Phase 5: decommission (after 30 days stable)

Uninstall Resilio, delete `.sync/` from each device (local only, since it is ignored), and drop
`/.sync` from any per-share patterns.

## 5. Constitution check

- **No vendor infrastructure:** private mode stays the default. The relay option is
  self-hosted, and nothing in this plan adds discovery services or telemetry.
- **Privacy:** plan text, tests and tracked files never name hosts, paths or contents of the
  real share; the trial uses copies on the owner's own machines.
- **Spec first:** every behavioural change above gets an `[S-…]` rule and a test that cites it.
- **Reversibility:** nothing in Phases 1–4 changes Resilio's data; rollback (§8) is always
  available until Phase 5.

## 6. Tests to write first (RED before implementation)

| AC | Requirement | Test (file :: name) |
|---|---|---|
| AC-1 | A remote delete moves the local file to the versions area | `crates/synth-engine/tests/sync.rs` :: `remote_delete_keeps_version` |
| AC-2 | A remote overwrite keeps the previous content as a version | `sync.rs` :: `remote_overwrite_keeps_version` |
| AC-3 | Versions older than the retention window are removed, newer kept | `crates/synth-fs/src/lib.rs` :: `sweep_respects_retention` |
| AC-4 | Unreadable paths and detached shares appear in `status --json` and clear when fixed | `sync.rs` :: `status_reports_scan_problems` |
| AC-5 | `init` leaves `secret.key` readable only by owner/SYSTEM/Administrators | `crates/synth-cli/src/keyacl.rs` :: `restricted_key_passes_verify`, `readable_key_is_refused`, `unrestricted_key_is_refused` |
| AC-6 | A batch tombstoning more than the limit is held, not applied | `sync.rs` :: `mass_delete_from_peer_is_held` |
| AC-7 | A file change triggers a scan without waiting for the interval | `sync.rs` :: `watcher_triggers_scan_without_waiting_for_interval` |
| AC-8 | A peer reachable only at its second address is connected | `crates/synth-transport-iroh/tests/iroh_sync.rs` :: `dials_alternate_addresses` (the memory transport ignores addresses) |
| AC-9 | Identical seeds converge with no transfer or conflicts | `sync.rs` :: `identical_seed_converges_without_transfer_or_conflicts` |

## 7. Task breakdown

Run `/tasks` before Phase 1. P1.1–P1.4 are independent, one PR each. P2.1 and P2.3 can run in
parallel; P2.4 waits for the decision in §9.

## 8. Rollback

At any point before Phase 5: stop the Synth Sync task on all three devices
(`synth-sync autostart uninstall`, then **Quit** in the tray menu), delete `.synth/` from each
share root, re-enable and start Resilio.
Resilio re-indexes the unchanged folder. Versions written by Synth Sync live in `.synth/`;
copy out anything needed before deleting it.

## 9. Open questions

1. **Reachability:** does the laptop need to sync away from the home LAN, and do the PCs
   already share an overlay VPN? This decides P2.4.
2. **Scope:** is any other Resilio folder in scope?
3. **Archive expectations:** is 30-day local version retention enough, or should versions be
   kept on one designated device only?
