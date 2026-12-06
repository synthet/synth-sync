# Spec: remaining gaps before the Resilio trial

**Status:** Draft 2 · 2026-12-06 · Source: [`../resilio-replacement-plan.md`](../resilio-replacement-plan.md) ·
Decision: [`../decisions/2026-12-06-cutover-gaps-plan.json`](../decisions/2026-12-06-cutover-gaps-plan.json)

Checked against `main` (338e1a6) on 2026-12-06 by two independent read-only reviewers. Already in the
code and **not** ticketed:
- P1.1 versions area
- P1.2 scan problems in status
- P1.3 key ACL
- P1.4 mass-delete guard
- P2.1 tray and start at logon
- P2.3 watcher (300 ms debounce, `scan.rs`)
- P2.5 keep-alive 2 s and idle timeout 6 s

Concurrent block fetch is in PR #2. P2.4 reachability waits for the owner (plan §9 Q1).

What is left before Phase 3 (trial) can run:

1. `dial_loop` (`crates/synth-engine/src/net.rs:22-43`) dials peers one after another, each with a 10 s
   handshake timeout, then sleeps a fixed 2 s. While the laptop is away, every round of dials waits up to
   10 s on it before it reaches the other desktop. Failing peers are retried every 2 s indefinitely. The
   P2.5 fast re-dial on network change is not implemented. The engine cannot see an address change today:
   `Transport::local_addrs` returns the bound sockets (`synth-transport-iroh/src/lib.rs:159-160`), which stay the
   same when an interface changes, so that part needs an interface-change signal (T-6).
2. Plan AC-8 has no test. Its right home is `crates/synth-transport-iroh/tests/iroh_sync.rs`; the plan's
   `sync.rs` is wrong, because the memory transport ignores addresses. Reachability option (a), an overlay
   VPN address added as a second `--addr`, depends on it.
3. Phase 3 needs a manifest of each trial copy to compare across devices. No such tool exists.
4. The tray rotates its log only at start (`bin/synth-sync-tray.rs:80-84`), so the log grows without
   limit during the planned 14-day unattended run.
5. The README does not document the firewall rule (P2.2) or adding a second address (P2.4 a). The plan's
   status lines, `service install` wording and §6 AC-8 test location are out of date.

## Acceptance criteria

AC-1: WHEN one configured peer is unreachable (its dial hangs until the handshake timeout) THEN a second, reachable peer that never dials back is connected within one dial interval plus its own handshake time, without waiting for the unreachable peer's timeout.
AC-2: WHEN dials to a peer keep failing THEN the delay before that peer's next attempt doubles from the dial interval up to a cap set in `NodeConfig` (default 10 s), AND the delay returns to the dial interval after any connection with that peer, inbound included.
AC-3: WHEN the dial loop sees a wall-clock jump (the system resumed from sleep) THEN every peer's delay resets to the dial interval and unconnected peers are dialed at once.
AC-4: WHEN A is configured for B with one unreachable address (a UDP socket the test binds on 127.0.0.1 and never reads) and one reachable address, and B holds no address for A, THEN A connects to B over Iroh within the handshake timeout and a file syncs, whatever the order of the two addresses (test `dials_alternate_addresses`).
AC-5: WHEN `synth-sync manifest <dir>` runs THEN it prints one line per regular file (relative path with `/` separators, size, BLAKE3 hex), sorted by UTF-8 path bytes with LF line endings, skipping `.synth/`, `.sync/` and the built-in default ignore patterns, plus the share's patterns when `--share <id>` is given; a golden-file test fixes the format.
AC-6: WHEN the scanned tree contains `*.sync-conflict-*` files THEN `manifest` lists them in a summary on stderr, and exits with code 3 if `--fail-on-conflicts` is given.
AC-7: WHEN the tray's log file grows past 10 MB while the tray runs THEN it is rotated (one old file kept) without restarting the tray.
AC-8: WHEN a reader follows the README THEN it finds the inbound UDP firewall rule for the listen port (Private profile only, admin needed), how to add an overlay VPN address as a second `--addr`, and `manifest` usage; AND the plan's §4 status lines, `service install` wording (Phase 4 step 3, §8) and §6 AC-8 test location match `main`.
AC-9: WHEN this PC's network interface addresses change (a Wi-Fi switch, a VPN coming up) THEN every peer's dial delay resets to the dial interval and unconnected peers are dialed at once.
