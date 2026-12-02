# Transport scorecard: Iroh vs rust-libp2p

**Date:** 2026-11-29 (engine row updated 2026-12-02) · **Versions:** iroh 1.5.0, libp2p 0.57.1 + libp2p-stream 0.5.0-alpha, rustc 1.97.0
**Machine:** 4-core Linux cloud container, loopback only. **Reproduce:** `benchmarks/transport-bench`,
`scripts/e2e-lan.sh`, `scripts/license-inventory.py`, `scripts/analyze-strace.py`.

Every row either has a value measured here or says **not measured** and why. Loopback numbers
measure CPU cost of the QUIC stack, not network performance.

## Measured

| Criterion | Iroh 1.5.0 | rust-libp2p 0.57.1 | How measured |
|---|---|---|---|
| Connection setup (fresh pair → first stream echo), median | 4.5–5.0 ms | 3.2–3.8 ms | 3 runs × 20 pairs, `transport-bench` |
| Throughput, 1 stream, 512 MiB | 3511–3605 Mbit/s | 2874–2970 Mbit/s | 3 runs, same workload |
| Throughput, 8 streams, 512 MiB | 3704–3961 Mbit/s | 2813–2971 Mbit/s | 3 runs, same workload |
| Synth Sync engine over the transport, 256 MiB file | 2038–2255 Mbit/s (was 1076–1235 before concurrent fetch) | not built | `bench_engine_sync_throughput`, 3 runs each |
| Normal deps, minimal feature set (crates in `cargo tree`) | 221 | 186 | iroh `tls-ring` only; libp2p `tokio,quic,macros` + libp2p-stream |
| Normal deps, NAT-traversal feature set | 230 | 236 | iroh defaults (adds portmapper); libp2p + `tcp,noise,yamux,mdns,kad,relay,dcutr,autonat,identify,upnp` |
| Licenses (Linux normal deps) | all MIT/Apache/BSD-style; **review:** `webpki-roots` CDLA-Permissive-2.0 (CA list data) | all MIT/Apache/BSD-style; nothing to review | `license-inventory.py` logic over `cargo metadata` |
| Clean release build time (4 cores) | 90–93 s / 99 s | 72 s / 100 s | min / NAT feature sets, empty target dir |
| Private-mode syscall check (netns with only `lo`, strace every connect/send) | only loopback, plus 8 data-free UDP route probes to 10.254.254.254:1 (`netdev` default-route lookup) | only loopback | `analyze-strace.py`, incl. negative control |
| Code to write the identical benchmark | 86 lines | 111 lines | non-blank, non-comment lines per module |
| Identity maps to Synth `DeviceId` | direct: `EndpointId` is the 32-byte Ed25519 key | needs conversion: `PeerId` is a multihash of the public key | used in `synth-transport-iroh` |
| Stream I/O traits | tokio `AsyncRead/AsyncWrite` natively | `futures::io` traits (tokio needs `compat`) | compiled both |
| Default network behaviour | n0 DNS lookup + n0 relays only via `presets::N0`; `presets::Minimal` has none | nothing unless composed in; Kademlia needs bootstrap peers you supply | read source + private-mode check |
| API stability signal | 1.x semver | 0.x (breaking minors); libp2p-stream is alpha | crates.io versions |
| MSRV | 1.91 | 1.88 | `cargo info` |

## Not measured here (needs real networks)

| Criterion | Why not measured | What to do |
|---|---|---|
| Hole punching success through home NAT / CGNAT / symmetric NAT | Container has no NAT | Run the 4-tier matrix from the research report: two home routers, one CGNAT mobile hotspot, one symmetric-NAT VM |
| Self-hosted relay fallback (iroh-relay vs libp2p circuit relay v2) | No second network to relay across | Deploy `iroh-relay` and a libp2p relay node on one VPS and force relay-only paths |
| Path migration (Wi-Fi ↔ cellular, NAT rebinding) | Needs real interface changes | Laptop test with interface toggling |
| UPnP / NAT-PMP / PCP port mapping | No gateway | Home router test |
| Cross-platform packaging (Windows, macOS, Android) | Linux container only | CI matrix build of `synth-cli` |
| Cross-language interop | Out of spike scope | Only matters if non-Rust clients become a goal |
| IPv6 | Loopback IPv6 not exercised | Add `[::1]` binds to the bench |

## Findings

1. **Both stacks are viable.** On loopback, Iroh moves about 20–30% more data per CPU second;
   libp2p sets up connections about 1 ms faster. Neither difference matters for a sync tool
   at LAN or WAN speeds.
2. **The engine, not the transport, sets end-to-end speed.** Originally the engine reached
   about 1.1 Gbit/s, around 30% of raw Iroh. Profiling a 256 MiB transfer after adding
   concurrent block requests (8 in flight, spread across peers) showed where the time goes:
   the network transfer itself takes 0.75–0.80 s (about 2.7 Gbit/s), the final whole-file hash
   0.10 s, and fsync plus rename 0.26–0.28 s. A further 0.4 s was spent checking a freshly
   created, all-zero staging file block by block; that check now runs only when resuming. The
   result is 2.0–2.3 Gbit/s end to end. What remains is durability and verification cost that
   the spec requires ([S-CT-3], [S-CT-5]), not transport overhead. Encoding block data as
   bytes instead of a `u8` sequence was also tried; it is wire-identical and made no
   measurable difference.
3. **Private mode is achievable with both.** With Iroh it depends on choosing
   `presets::Minimal` and `RelayMode::Disabled`, which `synth-transport-iroh` does. Iroh's
   `netdev` route probe uses UDP `connect()` and transmits nothing (verified: no data on
   those sockets). It still shows up in syscall audits and should be documented for
   security reviewers.
4. **Discovery is the real difference.** libp2p has mDNS, Kademlia, rendezvous, AutoNAT and
   DCUtR as composable, mature pieces. Iroh's LAN mDNS (`iroh-mdns-address-lookup`) and
   Mainline DHT lookup are separate **0.6.x** crates, and Mainline DHT means the public
   BitTorrent DHT, which strict private mode forbids.
5. **Ergonomics favour Iroh.** It needs less code, its identity is directly our `DeviceId`,
   it uses tokio-native streams, and it is semver-stable. libp2p's alpha `libp2p-stream` is the
   least stable part of a libp2p build.

## Recommendation

Keep **Iroh** as the default transport for the MVP. The `Transport` trait proved sufficient:
the engine runs unchanged over the in-memory and Iroh transports. Keep libp2p as the
alternative. **Re-open the decision** only if one of these happens:

- The real-network NAT matrix above shows materially worse hole punching or relay fallback for Iroh.
- LAN discovery via the 0.6.x `iroh-mdns-address-lookup` proves unreliable.
- A private DHT or rendezvous becomes a requirement. libp2p's Kademlia with user-supplied
  bootstrap peers fits strict mode; Iroh has no equivalent.
