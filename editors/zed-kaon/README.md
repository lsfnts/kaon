# Kaon Zed Extension (`zed-kaon`)

First-class Zed integration for **Kaon** (`kaon-lsp`): C/C++23 + `kaon.build`/`meson.build` LSP 3.18 with resident multi-client daemon (`kaon lsp --daemon`), KCAS v3 disk index, Clang Sema AST type hovers/inlay hints, inactive `#ifdef` dimming, `clang-tidy` quick-fixes, and interactive AST refactorings (Extract Variable, Extract Function, Inline Variable, Generate Out-of-Line Definition).

## Install in Zed (Dev Extension)

1. Build Kaon and make sure `kaon` is on your `PATH` (or configure `binary.path` below):
   ```powershell
   cargo build --release
   ```
2. In Zed, open **Extensions** (`Ctrl+Shift+X`), click **Install Dev Extension**, and select:
   ```
   E:\Documents\Projects\OSS\kaon\editors\zed-kaon
   ```
3. Optional — prioritize `kaon-lsp` over `clangd` in Zed's `settings.json`:
   ```json
   {
     "languages": {
       "C": { "language_servers": ["kaon-lsp", "!clangd"] },
       "C++": { "language_servers": ["kaon-lsp", "!clangd"] },
       "Kaon": { "language_servers": ["kaon-lsp"] },
       "Meson": { "language_servers": ["kaon-lsp"] }
     },
     "lsp": {
       "kaon-lsp": {
         "binary": {
           "path": "E:\\Documents\\Projects\\OSS\\kaon\\target\\release\\kaon.exe",
           "arguments": ["lsp", "--daemon"]
         }
       }
     }
   }
   ```
