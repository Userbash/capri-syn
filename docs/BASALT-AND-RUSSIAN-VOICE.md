# Basalt Local Inference, Context Guard & Russian/Multilingual Voice Support

This fork extends [`HaseebKhalid1507/capri-syn`](https://github.com/HaseebKhalid1507/capri-syn) (`synaps-avatar` v1.3.0) with first-class support for **Basalt** local LLM inference, **64K context-window overflow protection**, and a **low-latency Russian + English local voice pipeline** built on proven open-source libraries (`onnx-asr`, `piper-tts`, `soxr`, `tiktoken`).

---

## Summary of Changes

### 1. Basalt & Local OpenAI-Compatible Server Support (Rust + Installer)

| File | Changes |
|---|---|
| `src/settings.rs` | Added `valid_model_name()` allowing internal ASCII spaces in `local/<model>` identifiers (e.g. `local/Qwen3.8-Flash-Next UD-IQ2_XS` served by Basalt / LM Studio / llama.cpp) while preserving strict validation for cloud models and rejecting control characters or tabs/newlines. Expanded `voice.stt_model` allowlist with multilingual Whisper (`small`, `medium`, `large-v3-turbo`) and Sber GigaAM ONNX models (`gigaam-v3-e2e-ctc`, `gigaam-v3-e2e-rnnt`, `gigaam-v3-ctc`, `gigaam-v3-rnnt`). |
| `src/main.rs` | Routed `--set session.model=...` validation through `settings::valid_model_name()`. |
| `src/provider.rs` | Added `LocalKind::{Ollama, Basalt, Other}`, `local_kind(url)`, `LocalModelInfo`, and `parse_models_info()` to parse OpenAI-compatible `/v1/models` metadata (`owned_by`, `meta.n_ctx`, `status.value`) while keeping `Local::Up(Vec<String>)` backward-compatible. |
| `src/session.rs` & `src/view.rs` | Upgraded `Trouble::LocalDown` from `{ ollama: bool }` to `{ kind: LocalKind }` with Basalt-specific recovery diagnostics (`BASALT IS OFF` / ``basalt-worker start``). Added `Trouble::ContextFull` (`CONTEXT FULL`) so HTTP 400 context-overflow errors (`exceeds the context window` / `context_length_exceeded` / `maximum context length`) are no longer misreported as `Trouble::WrongModel`. |
| `src/voice.rs` | Added Russian hands-free closing phrases (`пока`, `до свидания`, `всё`, `хватит`, `стоп`, `хватит слушать`, `конец связи`) and politeness particles to `end_phrase()`. |
| `install.sh` | Added `Basalt` (`http://127.0.0.1:8080/v1`) to local server discovery (`SERVERS`) and updated `model_id()` to safely accept internal ASCII spaces in local GGUF model IDs. |

---

### 2. Synaps-Compatible Streaming Bridge for Basalt (`tools/capri-basalt-bridge`)

Added a lightweight, streaming-native OpenAI proxy (`tools/capri-basalt-bridge` + unit tests in `tools/test_capri_basalt_bridge.py`) addressing three real-world constraints of running Synaps 0.12.0 against a local 64K `parallel=1` Basalt engine:

1. **Space-free model slugging:** Synaps 0.12.0 rejects whitespace in `local/<model>` names, whereas Basalt serves exact GGUF names containing spaces (e.g. `Qwen3.8-Flash-Next UD-IQ2_XS`). The bridge exposes deterministic space-free slugs (`Qwen3.8-Flash-Next-UD-IQ2_XS`) on `/v1/models` and rewrites `model` back to the live Basalt ID on `/v1/chat/completions`.
2. **`parallel=1` request serialization:** A threading lock serializes concurrent inference requests cleanly so Basalt's GPU KV cache is never raced.
3. **BPE-accurate 64K Context Guard (`tiktoken` `o200k_base`):** Uses OpenAI's `tiktoken` (`o200k_base`) to enforce a sliding-window token budget (`44,000` tokens by default inside Basalt's `65,536` window), always preserving `system`/`developer` prompts and keeping `assistant(tool_calls) + tool` message pairs atomic. Includes a reactive retry if upstream still reports context overflow.

---

### 3. Russian & Multilingual Local Voice Engine (`tools/capri-voice`)

Upgraded `tools/capri-voice` from English-only (`*.en` Whisper + Kokoro EN) to a bilingual **Russian + English** local voice pipeline running entirely on CPU (zero VRAM taken from local LLM inference):

- **SOTA Russian STT via [`istupakov/onnx-asr`](https://github.com/istupakov/onnx-asr):** Integrated Sber's `gigaam-v3-e2e-ctc` / `gigaam-v3-e2e-rnnt` (int8 ONNX) with automatic Russian punctuation and capitalization, plus multilingual `whisper.cpp` (`small`, `medium`, `large-v3-turbo`) support.
- **Local Russian TTS via [`piper-tts`](https://github.com/rhasspy/piper) + [`soxr`](https://pypi.org/project/soxr/):** Automatically routes Cyrillic utterances to Piper ONNX (`ru_RU-irina-medium.onnx`, resampled to 24 kHz via `soxr.resample`) and Latin utterances to Kokoro EN.
- **Cyrillic-safe text & wake-word pipeline:** Fixed ASCII-only regex filters in `unloop()`, `junk()`, `dangles()`, `words_of()` (echo cancellation), and `wake_find()` / `wake_rest()`, added Russian wake-word phonetic variants, and enabled high-confidence `openWakeWord` acceptance (`score >= 0.90`) for `onnx-asr` backends.

#### Measured CPU Benchmarks (12 threads, Ryzen CPU)

| STT Backend / Model | Avg Latency | Avg Russian WER | Notes |
|---|---:|---:|---|
| `whisper.cpp` `small` (unoptimized `audio_ctx=0`, `auto`) | `2,527 ms` | `pt`/`en` misfires | baseline |
| `whisper.cpp` `small` (`lang=ru`, dynamic `audio_ctx`) | `469 ms` | `0.174` | fast fallback |
| `whisper.cpp` `large-v3-turbo` (`lang=ru`) | `2,173 ms` | `0.072` | high accuracy, slower |
| **`onnx-asr` `gigaam-v3-e2e-ctc` (int8)** | **`111 – 286 ms`** | **`0.030` (3%)** | **recommended default** |

Piper RU TTS (`ru_RU-irina-medium.onnx`): **~142–176 ms** per sentence (`RTF ~0.031`).

---

## Quick Setup (Basalt + Russian Voice + MCP)

1. **Start `capri-basalt-bridge`** (listening on `127.0.0.1:8081` → Basalt `127.0.0.1:8080`):
   ```bash
   python3 tools/capri-basalt-bridge --host 127.0.0.1 --port 8081 --upstream http://127.0.0.1:8080
   ```
2. **Configure Synaps** (`~/.synaps-cli/config`):
   ```ini
   provider.local.url = http://127.0.0.1:8081/v1
   model = local/Qwen3.8-Flash-Next-UD-IQ2_XS
   ```
   Optionally register local/remote MCP servers in `~/.synaps-cli/mcp.json` (`mcpServers` JSON schema) and run `synaps daemon reload`.
3. **Configure Capri** (`~/.config/synaps-avatar/settings.toml`):
   ```toml
   [session]
   model = "local/Qwen3.8-Flash-Next-UD-IQ2_XS"
   thinking = "low"
   rollover = false

   [voice]
   enabled = true
   stt_model = "gigaam-v3-e2e-ctc"
   silence_s = 0.8
   wake_word = true
   ```
4. **Install voice dependencies** into the isolated `capri-voice` venv:
   ```bash
   uv pip install kokoro-onnx==0.6.1 pywhispercpp==1.5.1 piper-tts "onnx-asr[hub]" soxr tiktoken
   ```
5. **Run all tests:**
   ```bash
   cargo test --locked
   python3 installer/test_parity.py
   python3 -m unittest tools/test_capri_basalt_bridge.py
   python3 -m unittest tools/capri-watch/test_capri_watch.py
   ~/.local/share/capri-voice/venv/bin/python -m unittest tools/test_capri_voice.py
   ```
