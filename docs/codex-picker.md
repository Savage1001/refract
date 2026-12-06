# Codex picker integration

The native (Rust/GPUI) model picker lives in `native/src/conversation_view/models.rs`, with catalog discovery in `native/src/assistant_runtime/codex_catalog.rs`. It does not use the retired Electron `store.*` preload API; preferences go through the native store described in [codex-preferences.md](codex-preferences.md).

On open, the picker first loads the saved preferences for the active connection (Codex CLI, ChatGPT account, or OpenCode — separate preference files, see the preferences document), then discovers models. For Codex, discovery queries the installed app server's paginated model list, keeping only models whose identifiers pass validation, with their supported reasoning efforts, default effort, and `isDefault` flag.

Selection normalization:

- With no saved model, the picker selects the catalog's default model, or the first listed model when none is marked default.
- A saved legacy model ID that unambiguously matches a catalog entry's legacy IDs resolves to that entry; favorites are canonicalized the same way and de-duplicated.
- If the saved reasoning effort is not supported by the selected model, the model's default effort is used.
- A failed preferences load surfaces as an unavailable picker rather than silently overwriting saved data. A failed save is reported with a **Retry saving** action; it blocks sending only when the failed save affects the current selection (model, effort, or speed), while a favorites-only save failure does not block sending. Discovery failure does not erase saved preferences, and a saved Codex model remains usable when the catalog fails to load.

The picker footer offers Standard and Fast for Codex (persisted as `fastMode`; OpenCode has no fast-mode field). The saved selection — model, effort, and, for Codex, `fastMode` — is passed to new and resumed conversations; whenever `fastMode` is present it maps to `service_tier` (`"fast"` or `"default"`) and `features.fast_mode=true` in the request config. Fast availability and usage depend on the selected model and account. [OpenAI speed documentation](https://learn.chatgpt.com/docs/agent-configuration/speed)
