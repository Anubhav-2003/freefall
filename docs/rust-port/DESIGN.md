# Freefall native: design

**Goal.** Freefall as one native binary per OS: no Python, no Electron, no
Swift runtime needed. Lowest latency and memory we can get, on macOS (Intel
and Apple silicon), Windows and Linux (x64 and arm64 each).

**Not goals.** Changing what the agent may do. The safety gate, Private mode,
consent and "Esc twice stops everything" behave as upstream, verdict for
verdict. Speed never comes from skipping a check.

## Approaches considered

1. *Rewrite everything from zero.* Throws away 38k lines of tested Rust.
2. *Swift/Python stay, patch for Intel.* Least work, but keeps a Python
   process and does not meet the performance goal.
3. **Finish the native brain on upstream's Rust workspace (chosen).** The
   line grammar, deny rules, Windows and Linux clients exist in Rust. Missing:
   the brain's loop, providers, risk half of the gate, server, and a macOS
   client. The v1 wire protocol stays, so every new part can be tested against
   the Python one, and either side can be swapped.

## Crates (`clients/`)

| Crate | Holds | Ported from |
|---|---|---|
| `brain/api` | Frame, Provider, Decider, questions | `types.py`, `providers/base.py`, `decide/base.py` |
| `brain/providers` | HTTP/SSE model adapters, deciders | `providers/`, `decide/` |
| `brain/safety` | risk, always-ask targets, typed line, ordered verdicts | `safety/gate.py` (rest) |
| `brain/engine` | prompt, turns, tasks, settle, verify | `brain/`, `tasks/` |
| `brain/server` | v1 protocol, sessions, loopback WebSocket | `server/` |
| `pixel` | swizzle, downscale, change map; AVX2/NEON/scalar | `capture/gate.py` |
| `macos` | ScreenCaptureKit, AX, CGEvent, Esc-twice tap | `app/Sources/FreefallClient` |
| `native` | the `freefall` binary: brain and client in one process | `cli.py` |

## Rules for every part

- The Python/Swift source is the reference. Port behaviour, not structure.
  Same user-visible strings and reasons. When unsure, the stricter reading.
- Anything safety related gets a parity test against the Python code.
- One current-thread tokio runtime; no locks on the hot path; frames are
  `Arc<[u8]>`, encoded once, never copied.
- SIMD through `std::arch` with runtime detection and a scalar twin that a
  test compares bit for bit. Standalone assembly only if a benchmark shows
  intrinsics losing.
- Dependencies pinned `=x.y.z`. No OpenSSL, no C++ toolchain.
- Tests never touch the real pointer, keyboard, screen or network.

## Order

1. macOS client, providers, safety (independent; parallel).
2. Engine, then server; the existing clients' end-to-end tests run against it.
3. One binary, benchmarks against the Python brain, six-target builds.
4. After that: voice, overlay drawing, Live, MCP, settings UI.
