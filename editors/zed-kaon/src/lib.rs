//! Official Zed Extension for Kaon (`kaon-lsp`).
//!
//! Launches or attaches to Kaon's single-process multi-client LSP 3.18 daemon (`kaon lsp --daemon`)
//! so all open Zed windows share ONE warm KCAS-v3 workspace index, `.pcm` module cache, and
//! Clang Sema / macro / clang-tidy cache. Also provides the slash command `/kaon-index` where the editor has those.

use zed_extension_api::{
    self as zed,
    lsp::{Completion, CompletionKind, Symbol, SymbolKind},
    settings::LspSettings,
    CodeLabel, CodeLabelSpan, LanguageServerId, Result, SlashCommand, SlashCommandOutput,
    SlashCommandOutputSection, Worktree,
};

struct KaonExtension;

impl zed::Extension for KaonExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<zed::Command> {
        let lsp_settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok();
        let binary_settings = lsp_settings.as_ref().and_then(|s| s.binary.as_ref());

        let command = binary_settings
            .and_then(|b| b.path.clone())
            .or_else(|| worktree.which("kaon"))
            .ok_or_else(|| {
                "kaon binary not found on PATH. Install it with `cargo install --path .` in Kaon's folder, or set `lsp.kaon-lsp.binary.path` in the settings.".to_string()
            })?;

        let args = binary_settings
            .and_then(|b| b.arguments.clone())
            .unwrap_or_else(|| vec!["lsp".to_string(), "--daemon".to_string()]);

        let env = binary_settings
            .and_then(|b| b.env.clone())
            .map(|m| m.into_iter().collect())
            .unwrap_or_default();

        Ok(zed::Command { command, args, env })
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Option<zed::serde_json::Value>> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|s| s.initialization_options);
        Ok(settings)
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Option<zed::serde_json::Value>> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|s| s.settings);
        Ok(settings)
    }

    fn label_for_completion(
        &self,
        _language_server_id: &LanguageServerId,
        completion: Completion,
    ) -> Option<CodeLabel> {
        let label = completion.label;
        let detail = completion.detail.unwrap_or_default();
        let (code, display_len, highlight) = match completion.kind {
            Some(CompletionKind::Function | CompletionKind::Method) if !detail.is_empty() => {
                let text = format!("{label} — {detail}");
                (text, label.len(), "function")
            }
            Some(CompletionKind::Class | CompletionKind::Struct | CompletionKind::Interface) => {
                (label.clone(), label.len(), "type")
            }
            Some(CompletionKind::Module) => (label.clone(), label.len(), "namespace"),
            Some(CompletionKind::Keyword) => (label.clone(), label.len(), "keyword"),
            _ => (label.clone(), label.len(), "variable"),
        };

        Some(CodeLabel {
            spans: vec![CodeLabelSpan::literal(
                code.clone(),
                Some(highlight.to_string()),
            )],
            filter_range: (0..display_len).into(),
            code,
        })
    }

    fn label_for_symbol(
        &self,
        _language_server_id: &LanguageServerId,
        symbol: Symbol,
    ) -> Option<CodeLabel> {
        let name = symbol.name;
        let highlight = match symbol.kind {
            SymbolKind::Function | SymbolKind::Method => "function",
            SymbolKind::Class | SymbolKind::Struct | SymbolKind::Interface | SymbolKind::Enum => "type",
            SymbolKind::Module | SymbolKind::Namespace => "namespace",
            SymbolKind::Constant => "constant",
            _ => "variable",
        };
        let len = name.len();
        Some(CodeLabel {
            spans: vec![CodeLabelSpan::literal(name.clone(), Some(highlight.to_string()))],
            filter_range: (0..len).into(),
            code: name,
        })
    }

    fn run_slash_command(
        &self,
        command: SlashCommand,
        args: Vec<String>,
        worktree: Option<&Worktree>,
    ) -> Result<SlashCommandOutput, String> {
        let wt = worktree.ok_or_else(|| "No active worktree for Kaon slash command".to_string())?;
        let root = wt.root_path();
        let file_arg = || {
            let raw = args
                .first()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("`/{}` requires a file path argument", command.name))?;
            if raw.starts_with('/') || raw.contains(':') {
                Ok(raw.to_string())
            } else {
                Ok(format!("{root}/{raw}"))
            }
        };

        let (label, cmd_args) = match command.name.as_str() {
            "kaon-index" => (
                "Kaon Workspace Index".to_string(),
                vec!["index".to_string(), "stats".to_string(), "--workspace".to_string(), root, "--json".to_string()],
            ),
            "kaon-layout" => (
                "Kaon Clang ABI Layout".to_string(),
                vec!["inspect".to_string(), "layout".to_string(), file_arg()?, "--workspace".to_string(), root],
            ),
            "kaon-bloat" => (
                "Kaon #include Bloat".to_string(),
                vec!["inspect".to_string(), "includes".to_string(), file_arg()?, "--workspace".to_string(), root],
            ),
            "kaon-time" => (
                "Kaon Compile-Time Flamegraph".to_string(),
                vec!["inspect".to_string(), "time".to_string(), file_arg()?, "--workspace".to_string(), root],
            ),
            "kaon-remarks" => (
                "Kaon LLVM SIMD & Inline Remarks".to_string(),
                vec!["inspect".to_string(), "remarks".to_string(), file_arg()?, "--workspace".to_string(), root],
            ),
            "kaon-analyze" => (
                "Kaon Clang Static Analyzer".to_string(),
                vec!["inspect".to_string(), "analyze".to_string(), file_arg()?, "--workspace".to_string(), root],
            ),
            "kaon-hotpath" => (
                "Kaon Real-Time Hot-Path & ABI Audit".to_string(),
                vec!["inspect".to_string(), "hotpath".to_string(), file_arg()?, "--workspace".to_string(), root],
            ),
            "kaon-arch" => (
                "Kaon #include Architecture & Cycle Analysis".to_string(),
                vec!["inspect".to_string(), "architecture".to_string(), "--workspace".to_string(), root],
            ),
            other => return Err(format!("unknown slash command `{other}`")),
        };

        // By its name, as the capability in `extension.toml` has it.
        let out = zed::process::Command::new("kaon")
            .args(cmd_args)
            .output()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let body = if text.is_empty() {
            String::from_utf8_lossy(&out.stderr).trim().to_string()
        } else {
            text
        };
        let range = (0..body.len()).into();
        Ok(SlashCommandOutput {
            text: body,
            sections: vec![SlashCommandOutputSection { range, label }],
        })
    }
}

zed::register_extension!(KaonExtension);
