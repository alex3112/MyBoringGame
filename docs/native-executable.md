# Native process image prototype, build 204

This experimental transformation makes the supplied game's machine code
the Windows process executable. It does not rename victory.exe, start a
launcher process, or load the main game executable as a prepared DLL.
The original executable is never overwritten.

It is not a recovered source-code rebuild or a complete native memory
port. The required game_pc_runtime.dll currently reuses VIctory's platform,
D3D12.X translation and compatibility memory backend, including the direct
CPU-buffer RAM path. GPU-only allocation conversion remains incomplete.
The title's companion libraries still use the existing import adapter.

## Build and create the image

```powershell
cargo build --release --locked -p victory -p game-pc-runtime --features diagnostics
./target/release/victory.exe native-build D:/Dump/game_scarlett_master.exe `
  --output D:/Dump/game_scarlett_pc.exe `
  --runtime ./target/release/game_pc_runtime.dll
```

Put the output alongside the package's original companion DLLs, manifest
and game data. The command refuses to overwrite an existing EXE or replace
a different PC dependency. Output must be outside the source repository.
Keep game_pc_runtime.dll beside the transformed executable.

An optional game-pc.toml beside the output selects the usual configuration:

```toml
[paths]
cache_dir = 'D:\GameCache'
```

Run the output EXE directly. For a binding-only check, set
VICTORY_NATIVE_VALIDATE=1 before starting it; original callbacks and entry
are then not called. Clear this setting for an actual game start.

## What changes in the executable

The rewriter preserves original section RVAs, file offsets, exports and
machine-code sections. It adds one execute/read .pcboot section containing
a Win64 entry stub, imports for the PC dependency and ExitProcess, and a
copy of the exception table extended with unwind information for the stub.
The output remains an EXE. The input's TLS callback list is deferred until
the original import slots have been bound; static TLS allocation remains
the Windows loader's responsibility. The transformed copy is unsigned.

Small restoration records and a BLAKE3 identity live in the output overlay.
At bootstrap the PC dependency parses those records in memory to recover
the original import/TLS/entry metadata and verify byte-for-byte original
identity. It does not extract or map a second main game image. The process
image comes from GetModuleHandle(NULL). Initialization happens after the
OS loader lock is released, before original callbacks and entry.

The dependency binds the main image and companion libraries, installs the
existing platform adaptations, then calls the original entry on the
Windows startup thread. A borrowed main image has no FreeLibrary ownership.
Only companion libraries are mapped through the existing DLL adapter.

The original machine-code sections are unchanged on disk. Existing NRMB
hooks and platform patches still run in memory before original game code.
This separation matters: a valid Windows EXE alone does not establish that
all resources have native PC allocation or that readbacks are eliminated.

## Validation

The synthetic Windows integration test compiles a tiny program with an
entry returning a sentinel and a PC dependency that enters that unchanged
code. Windows launches the transformed EXE; the test verifies the process
path and original entry's exit result. Unit tests check exact identity
restoration, unchanged code sections and rejection of truncated/tampered
restore data. Real-file reports, logs and process module lists stay outside
the repository.

```powershell
cargo test --release --locked -p victory-loader native::tests
cargo test --release --locked -p victory-loader --test native_exe
```

Real game validation must separately establish original-code startup,
image presentation, input, game progression, streaming, exit/relaunch,
correct resource placement and actual transfer reductions. Do not equate
a successful binding-only check or presentation call with validated gameplay.
