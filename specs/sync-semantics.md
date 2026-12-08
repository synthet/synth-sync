# Synth Sync — Synchronization Semantics

**Status:** Draft 0.1 (normative for the Phase 1 spike; marked items are future work)
**Scope:** How devices agree on the contents of a shared folder ("share"): versions,
conflicts, deletions, permissions, filenames, and on-disk installation.

Rules are tagged `[S-<area>-<n>]`. Tests in the workspace cite these tags so each rule has
an executable check. **MUST/SHOULD/MAY** follow RFC 2119. Items marked *(spike)* describe
what the Phase 1 implementation does where it is intentionally simpler than the target.

---

## 1. Terms

| Term | Meaning |
|---|---|
| Device | An installation with a long-lived Ed25519 key. Its **DeviceId** is the 32-byte public key (the Iroh `EndpointId` when Iroh is the transport). |
| Short id | First 8 bytes of the DeviceId, big-endian `u64`. Used as the version-vector key. |
| Share | A folder synchronized between a set of devices, identified by a random 128-bit **ShareId**. |
| Member | A device authorized for a share, with role `ReadWrite` or `ReadOnly`. |
| Entry | Metadata for one path in a share: kind, version vector, size, mtime, content hash, block hashes, deleted flag. |
| Local index | A device's entries for its own disk state (including entries it adopted from peers). |
| Remote index | The latest entries a device has received from each peer. |

## 2. State machine for a single path

Each path on each device is in exactly one state:

```text
           scan sees change                remote dominates
  ┌──────────┐ ─────────────▶ ┌─────────┐ ◀──────────────── (any)
  │ InSync   │                │ Changed │
  └──────────┘ ◀───────────── └─────────┘
       ▲  ▲      index sent          │
       │  │                          │ remote concurrent
       │  │   install verified       ▼
       │  └──────────────────── ┌──────────┐
       │                        │ Conflict │── loser preserved as conflict copy
       │                        └──────────┘
       │      fetch complete + verified
       └────────────────────── ┌─────────┐
                               │ Needed  │◀── remote dominates local
                               └─────────┘
                                   │ invalid name / collision
                                   ▼
                               ┌─────────┐
                               │ Blocked │  surfaced to user, no disk change
                               └─────────┘
```

- **[S-SM-1]** A device MUST NOT modify a path on disk unless the on-disk state matches the
  local index entry for it at the moment of the change. If it does not match, the device MUST
  first rescan that path (which may turn an update into a conflict).
- **[S-SM-2]** Filesystem watcher events are hints only. A full scan MUST run at startup and
  periodically; correctness MUST NOT depend on watcher delivery.
- **[S-SM-3]** `Blocked` paths are reported via status/API and retried on the next pull pass;
  they are never silently dropped.
- **[S-SM-4]** A share is **attached** only while its root is a directory holding the `.synth`
  marker directory. A device MUST NOT scan or pull a detached share, and MUST NOT re-create
  the root of a share that already has index entries. Otherwise an unplugged drive, an
  unmounted volume, a moved folder or an empty folder in its place would look like "every file
  was deleted" and the deletion would reach every peer. The root and marker are created only for
  a share with no index yet.
- **[S-SM-5]** A scan records only what it observed. A path the walk could not observe (a
  directory it cannot list, an entry whose metadata it cannot read) is **uncertain**: index
  entries at or below it MUST NOT be tombstoned. A file it sees but cannot read (locked by
  another program, no permission) is skipped for that pass and keeps its entry. One unreadable
  path MUST NOT abort the scan of the rest of the share. A root that cannot be read at all
  fails the whole scan.

## 3. Version vectors

- **[S-VV-1]** Every entry carries a version vector `VV: ShortId → u64`. Absent keys are 0.
- **[S-VV-2]** Comparison: `a ≤ b` iff `a[k] ≤ b[k]` for all `k`. Outcomes: `Equal`,
  `Greater` (a dominates), `Less`, `Concurrent`. This is a partial order.
- **[S-VV-3]** When device `d` records a local change, it sets
  `VV[d] := max(VV[d] + 1, unix_seconds_now)`. Using wall-clock as a floor means a device whose
  database was lost does not reuse old counters and accidentally produce "older" versions.
  Clock skew can only make counters larger, never break ordering.
- **[S-VV-4]** `merge(a, b)[k] = max(a[k], b[k])`. Merge is commutative, associative, idempotent.
- **[S-VV-5]** *(future)* Pruning: entries for devices removed from the share (section 7) MAY be
  dropped from vectors once every remaining member has acknowledged an index sequence that
  includes the removal. Vectors MUST NOT be pruned otherwise.

## 4. Reconciliation

Let `L` be the local entry for a path (possibly absent) and `R` a remote entry from an
authorized `ReadWrite` member.

| `cmp(R.vv, L.vv)` | Action |
|---|---|
| `L` absent | Adopt `R` (fetch content unless deleted/dir). |
| `Less` | Nothing. |
| `Equal` | Nothing if the entries are identical; otherwise as `Concurrent` ([S-RC-7]). |
| `Greater` | Adopt `R` (subject to [S-SM-1]). |
| `Concurrent` | Conflict resolution below. |

- **[S-RC-1]** Two concurrent entries with identical observable content (same kind, deleted
  flag, and content hash) are **not** a conflict: the device adopts `merge(L.vv, R.vv)`.
- **[S-RC-2]** Otherwise the winner is chosen by a deterministic rule evaluated identically on
  every device, so all devices pick the same winner without communicating:
  1. A non-deleted entry beats a deleted one (data is never lost to a concurrent delete).
  2. A directory beats a file (a directory may contain other synced data).
  3. Larger `mtime` wins.
  4. Larger `modified_by` DeviceId wins (tie-break).
- **[S-RC-3]** Only the device whose local entry **loses** resolves the conflict: it preserves
  the loser ([S-RC-4]) and records the winner's content under `vv = merge(L.vv, R.vv)` (not
  incremented). The winning device changes nothing. Its entry is dominated by the merged one, so
  it adopts the merged entry when it arrives, and that is a metadata-only update because the
  content is identical.
  *Why the winner must not merge:* a merged vector dominates the loser's vector. If the
  winner adopted it and sent it to the loser before the loser saw the raw winning entry, the
  loser would treat it as a plain newer version and overwrite its edit without a copy. An
  early draft of this spike did exactly that. A 1-in-15 integration-test failure exposed it,
  and the no-loss gossip property in `synth-core` now guards against it.
- **[S-RC-4]** If the **loser** is a non-deleted file whose content this device holds on disk,
  the device MUST rename it to a conflict copy before installing the winner:
  `<stem>.sync-conflict-<YYYYMMDD-HHMMSS>-<SHORTID>.<ext>` where the timestamp is the loser's
  mtime (UTC) and `SHORTID` is the first 7 base32 characters of the loser's `modified_by`.
  Because the name is derived only from the loser entry, two devices holding the same loser
  create the same conflict path with the same content, which then merges by [S-RC-1].
- **[S-RC-5]** The conflict copy is a new ordinary file, scanned and synced normally.
- **[S-RC-7]** Two entries with **equal** vectors but different content or metadata (possible
  when different devices resolve different conflict pairs to the same merged vector) are
  resolved by exactly the same rules as concurrent entries. Without this rule such devices
  would each consider the other up to date and diverge silently. (Found by the gossip
  property test in `synth-core`.)
- **[S-RC-6]** Content is never merged automatically. *(future)* Per-type merge plugins MAY be
  added for text/structured formats.

## 5. Deletions and tombstones

- **[S-TB-1]** Deleting a file creates a tombstone entry (`deleted = true`) with an incremented
  vector. Rows are never removed on delete; otherwise a returning offline peer would resurrect
  the file.
- **[S-TB-2]** A remote tombstone that dominates the local entry deletes the local file.
  Directories are deleted only when empty after child deletions are applied; deletions run
  deepest path first, creations shallowest first.
- **[S-TB-3]** A non-empty directory that a peer deleted, but that still holds local unsynced
  files, is rescanned and re-created (its vector is incremented), so the local files survive.
- **[S-TB-4]** *(future)* Tombstone garbage collection: a tombstone MAY be purged only after
  every current member has acknowledged a local sequence number at or beyond the tombstone's
  sequence **and** an administrator retention window (default 30 days) has elapsed. A
  "forget device" action removes a member from the acknowledgement set. *(spike: tombstones
  are kept forever.)*
- **[S-TB-5]** Files deleted or replaced by sync are kept in the per-share versions area
  `.synth/versions/<dirs>/<stem>~<YYYYMMDD-HHMMSS>[-n]<.ext>` (UTC time of the change), since
  sync is not backup. A deleted file is moved there. A replaced file is hard-linked (copied
  where links are unsupported) *before* the atomic rename installs the new content, so an
  interrupted install never loses the old file. Versions older than `keep_versions_days`
  (default 30; 0 disables the area) are swept hourly. The area lives in `.synth`, so each
  device keeps its own ([S-CT-6]).
- **[S-TB-6]** Mass-deletion guard. If one pull pass would delete at least 10 live entries
  **and** more than `max_delete_percent` (default 50; 100 disables) of the live entries, the
  device applies everything else but holds those deletions (their rows stay pending) and
  reports why. An operator releases the current hold with `share accept-deletes`; an accept
  given while nothing is held is refused, so it cannot pre-authorise a later wipe. This is the
  network-side twin of [S-SM-4]: it covers a peer whose folder was wiped or replaced.
  A wipe arrives as a burst of index batches, so deletions are applied only after a share's
  incoming index has been quiet for 1 s (other changes apply at once), and deletions applied in
  the previous 2 minutes count towards the threshold. Without this, a burst split across pull
  passes could slip under the threshold in pieces (found as a 1-in-5 test flake).

## 6. Content, blocks and installation

- **[S-CT-1]** File content is identified by BLAKE3 of the whole file. Entries also carry a
  BLAKE3 hash per fixed 1 MiB block (the final block may be shorter).
- **[S-CT-2]** A receiver fetches blocks by `(share, content_hash, block_index)`. A peer serves a
  block only if its current on-disk file for that entry still has that content hash; otherwise
  it answers `Unavailable` and the receiver tries another peer or retries later. A receiver
  MAY request several blocks concurrently from several peers (the spike keeps 8 in flight and
  starts block `i` at peer `i mod n`), because every block is verified independently
  ([S-CT-3]).
- **[S-CT-3]** Every received block is verified against its block hash before being written. The
  assembled file is verified against the content hash before installation.
- **[S-CT-4]** Blocks already present locally (same index and hash in the existing local
  file, or already verified in a partial download) MUST NOT be re-fetched. This makes small
  edits to large files cheap and makes interrupted transfers resumable.
- **[S-CT-5]** Installation: write to `<share>/.synth/tmp/<content_hash>.part`, verify, fsync,
  set mtime, atomically rename onto the target path, fsync the parent directory, then
  commit the index row. If the process crashes after the rename but before the commit, the next
  scan finds a file whose hash equals the wanted entry and records it without re-transfer.
- **[S-CT-6]** The `.synth` directory at the share root is reserved: it is never scanned, synced
  or accepted from the wire.

## 7. Membership and authorization

### 7.1 Target model (signed ACL)

- **[S-AC-1]** Each share has an **owner set** of devices allowed to change membership. The
  creator is the initial owner.
- **[S-AC-2]** Membership is a replicated, signed log: each record `{share, seq, device,
  role | removed, signer, signature}` is valid only if `signer` was an owner at the previous
  record. Concurrent records from different owners are ordered by `(seq, signer)`; a removal
  beats an addition of the same device at the same `seq` (fail closed).
- **[S-AC-3]** Revoking a device prevents future protocol operations once peers learn the
  revocation. It cannot recall data already downloaded. For encrypted untrusted replicas a
  revocation MUST rotate the share data key for future content.
- **[S-AC-4]** Device introduction: an invitation is a signed capability
  `{share, role, expiry, inviter, peer hints, nonce, sig}` from an owner. A device presenting a
  valid unexpired invitation is admitted by any online member, which appends the membership
  record on the owner's behalf only if the invitation was signed by an owner. Peers that were
  offline learn the new member from the replicated log, not from the new device's claim.

### 7.2 Enforcement (both models)

- **[S-AC-5]** A connection from a device that is not a member of any share in common MUST
  receive no index data and no blocks. The connection is closed.
- **[S-AC-6]** Index entries received from a `ReadOnly` member MUST be ignored for
  reconciliation by every other device. Read-only enforcement does not depend on the read-only
  device's own software behaving.
- **[S-AC-7]** A device whose own role is `ReadOnly` ("receive-only") scans local edits but
  never advertises them. When a remote update arrives for a locally edited path, the local
  file is preserved as a conflict copy and the remote version is installed. *(future)* a
  "revert local changes" action.
- *(spike)* Membership is static per-device configuration (like Syncthing's device list); the
  signed log of 7.1 is not implemented.

## 8. Filenames and paths

- **[S-PA-1]** Wire paths are relative, `/`-separated, UTF-8, NFC-normalized. They MUST NOT
  be empty, absolute, or contain empty, `.`, `..` components, NUL, or a leading `.synth`
  component. Invalid wire paths are rejected and the entry is ignored.
- **[S-PA-2]** A device MUST NOT write outside the share root. Before writing, every existing
  ancestor of the target inside the root MUST be a real directory (not a symlink or reparse
  point). *(future)* use `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` on Linux and
  handle-relative APIs elsewhere to close the check-then-use race.
- **[S-PA-3]** Each path has a **collision key**: NFC → Unicode lowercase. When the share's
  filesystem is case-insensitive (detected at startup by a probe file in `.synth/`, or forced
  by configuration), before creating a path a device MUST check for a live entry or on-disk
  name with the same collision key but a different spelling, **for the path and for each of its
  ancestors**. If one exists, the new path is `Blocked` (not overwritten, not mangled).
  Case-sensitive filesystems store both names.
  The check MUST run before the device compares the disk with its index ([S-SM-1]): on a
  case-insensitive filesystem a lookup of `photo.nef` finds `Photo.NEF`, and treating that as
  a local change would record a phantom entry under the second spelling. (Found when the test
  suite first ran on Windows.)
  Policy choice: *skip object and report*. Rejecting the whole share or mangling names were
  considered and rejected as more surprising.
- **[S-PA-4]** Names unrepresentable on the local platform (on Windows: reserved device names
  `CON, PRN, AUX, NUL, COM1–9, LPT1–9`, trailing dot or space, `<>:"\|?*`, `\`, control
  characters) are `Blocked` on that device only; other devices still sync them.
- **[S-PA-5]** Symlinks: default policy is *ignore* (not scanned, not synced). *(future)*
  per-share *preserve* policy storing the link target as data, never followed.
- **[S-PA-6]** Renames are a delete of the old path plus a create of the new path. Content
  addressing means the receiver can satisfy the create from blocks it already holds locally
  *(future: lookup by block hash across the share, not only the same path)*.

## 9. Index exchange

- **[S-IX-1]** Every local entry change gets a new, strictly increasing local sequence number.
- **[S-IX-2]** On connect, a device sends its full local index for each share the peer is a
  member of; afterwards it sends only entries with a sequence greater than the last one sent on
  that connection. *(future)* persist per-peer acknowledged sequences to avoid full resends.
- **[S-IX-3]** Devices forward adopted entries (their local index includes them), so changes
  propagate over multiple hops (A→B→C) without A and C connecting.
- **[S-IX-4]** When two connections exist between the same pair of devices, both keep the one
  dialed by the device with the smaller DeviceId and close the other.
- **[S-IX-5]** Each configured peer is dialed independently, so a dial that is slow or hangs
  never delays dials to other peers. After a failed dial, the wait before the next one doubles,
  starting at the dial interval and capped at `dial_backoff_max` (default 10 s). Any connection
  with the peer, inbound or outbound, resets the wait to the dial interval once its control
  handshake completes; a connection the peer accepts and then drops before the handshake counts
  as a failed dial.
- **[S-IX-6]** When the wall clock jumps (the device resumed from sleep, or its clock was set),
  the device's network interface addresses change (a Wi-Fi switch, a VPN coming up), or a
  redial is requested, every peer's wait resets, dials in progress are abandoned, and
  unconnected peers are dialed at once. A jump is a once-a-second check that took more than
  5 s longer on the wall clock than it slept, so a runtime stall that long (a debugger, a
  starved scheduler) also counts as a wake; the cost is one early round of dials.

## 10. Ignore patterns

- **[S-IG-1]** Each share has an ignore set: per-share patterns from the device's configuration
  plus built-in defaults (`/.sync` and `*.!sync` left by Resilio Sync, `desktop.ini`,
  `Thumbs.db`, `ehthumbs.db`, `.DS_Store`, Office `~$*` owner files). *(spike)* Patterns
  are local configuration and are not synchronized; devices of one share SHOULD use the same
  list.
- **[S-IG-2]** Syntax: one pattern per line, blank lines and `#` comments allowed. A bare
  `name` matches that component at any depth, a leading `/` anchors at the share root, `a/b`
  matches consecutive components, `*` and `?` never cross `/`, and a matched directory
  ignores everything below it. Matching is case-insensitive.
- **[S-IG-3]** An ignored path is not scanned, not advertised, not installed or deleted on
  behalf of a peer, and not tombstoned. An entry recorded before its path became ignored is
  kept unchanged.

## 11. Open decisions

| # | Question | Current position |
|---|---|---|
| 1 | Symmetric multi-writer vs owner roles for data | Symmetric for data; owners only for membership ([S-AC-1]). |
| 2 | Automatic tombstone expiry | Only via [S-TB-4]; never purely time-based. |
| 3 | Case collision policy | Skip and report ([S-PA-3]). |
| 4 | Revocation requires key rotation | Only for encrypted untrusted replicas ([S-AC-3]). |
| 5 | Virtual files influence protocol now? | Partly: block-level fetch by hash ([S-CT-2]) is what on-demand placeholders need; no other protocol change planned. |
| 6 | Deterministic vs randomized encryption for untrusted replicas | Undecided; affects dedup. |
| 7 | Wire encoding | Spike uses postcard (serde) with a 4-byte length prefix and a protocol version in `Hello`. Protobuf remains an option before 1.0. |
