# Tasks: remaining gaps before the Resilio trial

| ID | Task | Owner role | Files | Depends on | ACs | Verification |
|---|---|---|---|---|---|---|
| T-1 | Dial each peer from its own long-lived task (spawned with `inner.spawn`) with per-peer exponential backoff, a configurable cap and a reset on wake; add a hanging-dial mode to the memory transport for the test | engine | crates/synth-engine/src/net.rs, crates/synth-engine/src/lib.rs, crates/synth-transport/src/memory.rs, crates/synth-engine/tests/sync.rs, crates/synth-cli/src/run.rs, crates/synth-transport-iroh/tests/iroh_sync.rs | | AC-1, AC-2, AC-3 | cargo test -p synth-engine |
| T-2 | Add the plan's AC-8 test over Iroh: a peer reachable at only one of two addresses connects; if it fails, fix `IrohTransport::connect` only | transport | crates/synth-transport-iroh/tests/iroh_sync.rs, crates/synth-transport-iroh/src/lib.rs | | AC-4 | cargo test -p synth-transport-iroh dials_alternate_addresses |
| T-3 | Add `synth-sync manifest <dir> [--share <id>] [--fail-on-conflicts]` for comparing trial copies (BLAKE3, byte-sorted, LF, golden-file test) | cli | crates/synth-cli/src/main.rs, crates/synth-cli/tests/ | | AC-5, AC-6 | cargo test -p synth-cli manifest |
| T-4 | Rotate the tray log by size while the tray runs, not only at start | cli | crates/synth-cli/src/bin/synth-sync-tray.rs | | AC-7 | cargo test -p synth-cli |
| T-5 | README: firewall rule, second-address (overlay VPN) setup, manifest usage; bring the plan's status lines, service-install wording and §6 AC-8 test location up to date | docs | README.md, specs/resilio-replacement-plan.md | T-2, T-3, T-4 | AC-8 | review README and plan against main |
| T-6 | Reset dial backoff when this PC's network interface addresses change; add an interface-change signal the engine can watch | transport | crates/synth-engine/src/net.rs, crates/synth-transport/src/lib.rs, crates/synth-transport-iroh/src/lib.rs | T-1 | AC-9 | cargo test -p synth-engine |
