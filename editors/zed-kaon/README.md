# Kaon Zed Extension (`zed-kaon`)

First-class Zed integration for **Kaon** (`kaon-lsp`): C/C++23 + `kaon.build`/`meson.build` LSP 3.18 with resident multi-client daemon (`kaon lsp --daemon`), KCAS v3 disk index, Clang Sema AST type hovers/inlay hints, inactive `#ifdef` dimming, `clang-tidy` quick-fixes, and interactive AST refactorings (Extract Variable, Extract Function, Inline Variable, Generate Out-of-Line Definition).

## Install in Zed or Gram (Dev Extension)

1. Install Kaon into `PATH`, from its folder (or configure `binary.path` below):
   ```
   cargo install --path .
   ```
2. In the editor, open **Extensions** (`Ctrl+Shift+X`), click **Install Dev Extension**, and select the folder
   `editors/zed-kaon`. This needs Rust, and gets the grammar for build files.
3. Optional — use `kaon-lsp` instead of `clangd`, in `settings.json`:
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
           "path": "/path/to/kaon",
           "arguments": ["lsp", "--daemon"]
         }
       }
     }
   }
   ```
