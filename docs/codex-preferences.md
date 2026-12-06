# Codex preferences integration

The native app stores assistant picker preferences in the Refract profile as one JSON file per connection, implemented in `native/src/assistant_preferences.rs` (`load_assistant_preferences` / `save_assistant_preferences`):

- Codex CLI: `codex-preferences.json`
- ChatGPT account: `codex-account-preferences.json`
- OpenCode: `opencode-preferences.json`

`AssistantPreferences` serializes camelCase with `deny_unknown_fields`: `model` and `reasoningEffort` (both nullable, both required as fields), `favorites` (required array), and optional `fastMode` (omitted when unset; JSON `null` is rejected). Unknown fields, non-object JSON, files over 1 MiB, symlinked/hard-linked or non-regular preference files, and any value failing validation are rejected without overwriting the existing file. A missing file loads as defaults (`model: null`, `reasoningEffort: null`, `favorites: []`, `fastMode` unset); saving validates first, then writes through a staged temporary file synced to disk and persisted over the target, replacing the complete snapshot.

Validation (`AssistantPreferences::validate`, per connection):

- `model` and each favorite must be a valid identifier: non-empty, at most 200 UTF-16 code units, unchanged by JS-whitespace trimming, and free of ASCII control characters. Favorites are capped at 500 and must be unique.
- For Codex connections, `reasoningEffort` must be one of `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra` when set.
- For OpenCode, `reasoningEffort` is the model variant and must be non-empty, at most 200 UTF-16 code units, and contain no whitespace, ASCII control characters, `#`, or `/`; `fastMode` must be absent for OpenCode.

A null `model` or `reasoningEffort` uses the catalog default for the selected connection (see [codex-picker.md](codex-picker.md)). Because saves replace the whole snapshot, any other writer must coordinate updates to avoid lost changes.
