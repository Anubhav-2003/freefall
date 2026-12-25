# Freefall native: status

One program, `freefall`, with the client and the brain in the same process. It
speaks the same v1 protocol as the Python brain, so either side can still be
swapped for the original.

## Run it

```bash
cd clients && cargo build --release -p freefall-native
```

```bash
./target/release/freefall --fake --text "zoom in"
```

That uses a simulated desktop: nothing on the computer is read or touched.

To use a ChatGPT plan instead of an API key:

```bash
./target/release/freefall login
```

It starts [GG Login](https://github.com/corridor/gg-login) (0.6.0 or later,
needs Node.js) and opens Codex's own ChatGPT sign-in when needed. Freefall then
plans with `gg-login:default`; without GG Login it runs the signed-in Codex
itself (`chatgpt:default`). Both keep one locked-down Codex open: no shell, web,
apps or MCP servers, checked before anything is sent.

With that, a model key in the environment (for example `OPENROUTER_API_KEY`) or
a local model in `~/.config/freefall/config.toml`:

- `freefall --text "..."`: dry run, says what it would do. It captures the
  screen and sends it to the model.
- `freefall --mode guide --text "..."`: answers about the screen, never acts.
- `freefall --mode background --private "App" --text "..."`: acts inside that
  one app only; the model sees only that app.
- `freefall serve`: the brain alone, for the existing clients.

macOS asks for Screen Recording and Accessibility the first time.

## Measured on an Intel MacBook (x86_64, macOS 26.5)

`clients/scripts/bench/`, same socket protocol, scripted model (no network):

| | Python brain | Native brain |
|---|---|---|
| Start to first reply | 580-670 ms | 14-24 ms |
| Resident memory | 47-61 MB | 11-12 MB |
| Request to first action (median) | 1.5-1.8 ms | 0.6 ms |
| Installed size | 51 MB of Python packages, plus Python | 8.8 MB, one file |

The first start after a build or download took about 3.4 s once. A hosted
model's own reply time, usually seconds, is on top and is the same for both.

One step on a ChatGPT plan (GPT-6.1 Terra, one 1280x800 picture, seconds):
Python 5.3-6.3, native through GG Login 5.0-6.4, native straight through Codex
5.7-6.3.

SIMD pixel kernels against the scalar twin, 2880x1800: BGRX to RGB 3.4x,
halving 2.2x, changed area 7.7x (AVX2). NEON is written but has not run yet.
The kernels are not wired into the capture paths yet.

## Platforms

| Target | State |
|---|---|
| macOS Intel | built, tested, benchmarked |
| macOS Apple Silicon | built (7.9 MB); not run |
| Linux x64, ARM64 | type-checked and linted; not linked or run |
| Windows x64, ARM64 | type-checked and linted; not linked or run |

`.github/workflows/native.yml` builds and tests all six on real machines of each
kind. It has not run yet.

## Not done

- No test yet on a real screen with real input.
- `drive` mode (the whole desktop) is refused until it has a consent step.
- `open "App"` works on macOS only.
- Speech models that run inside Python (use whisper-local), an open microphone,
  routines, MCP, the drawing overlay and the settings app.
- Server settings are not read from `config.toml` (models and keys are).
- Providers left out of the planner: realtime, gemini-live, gemini-computer-use.
- Live mode is in (`brain/live`: OpenAI Realtime, Gemini Live, duplex, `fake:`), tested only against scripted servers. Not ported: Qwen, the native computer-use grounder (the same model is asked for a `click X Y` line), SOCKS proxies.

## Safety

The deny rules, always-ask targets and risk checks are the Python ones, compared
case by case with Python's answers (`brain/gate/tests`, `brain/safety/tests`).
An engine error denies, an unanswered confirmation is a no, and a hosted safety
checker is used only when it is named.
