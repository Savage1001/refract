# Refract assistant reference

See the [Refract README](../../README.md#ai-assistants) for provider setup and the [local execution security model](../../SECURITY.md#local-execution) for permissions and limitations.

## Provider connections

### Google Antigravity

1. In **Settings → Antigravity connection**, choose **Sign in with Google**. Refract shows download progress if it needs to install the official CLI, then opens Google sign-in in your browser.
2. Open a project and select **Antigravity** in the conversation model picker. Refract displays tool permission requests in the conversation.

If you already signed in through the CLI, Settings shows the connection and offers **Sign out** for the shared account. Available models and thinking levels come from your Antigravity account. Google manages credentials and plan usage.

## Attachments and voice

Selected UTF-8 text attachments (`.txt`, `.md`, `.tex`, `.bib`, and `.csv`) include a quoted preview in the assistant request, up to 16 KiB per file and 32 KiB in total. This lets small text attachments work without starting a provider shell. Previews explicitly mark truncation; larger files, binary documents, and any remaining content require the provider's file tools. Full attachment copies and their paths remain available. Preview text is not added to Refract's displayed chat history; the provider receives it as part of the request.

Refract does not currently provide voice conversations. It uses Codex's app-server text-and-image interface; the interactive Codex CLI's [experimental voice mode](https://learn.chatgpt.com/docs/changelog?date=2026-09-10&index=2) is separate from that integration.

## Assistant LaTeX diagnosis

During an assistant response, Refract gives Codex, OpenCode, and Antigravity a temporary, project-scoped build and package lookup interface.

- **Build.** The build uses the same configured root, engine, working directory, flags, externally configured TeX tools, bibliography passes, and environment as the editor build. Each response includes a unique ID, exit status, recent compiler output, and the PDF path when a PDF was produced. The build replaces `.refract-build/main.log`; earlier logs and PDFs are not evidence of a new build. Compiler output is capped, so inspect the current log for details. Cancellation also stops the assistant's compiler.
- **Package lookup.** The package lookup uses the configured `kpsewhich` with the project working directory and inherited TeX search environment. It answers whether a `.sty` file can be found, not whether the package is compatible or complete.
- **Missing packages.** Refract does not install packages automatically or update its external TeX installation. Builds remain offline. When a package is missing, use a properly licensed project-local copy where suitable, or report the dependency as a blocker; redistributing any TeX component with Refract requires a separate source, build, relinking, and licensing review.
- **Output review.** A successful build and PDF signature do not establish correct layout or references: inspect the PDF and warnings separately. Visual inspection depends on the assistant provider's available tools and must be reported accurately.

## Fast assistant tools

Codex, OpenCode, and Antigravity receive a temporary authenticated MCP connection named `refract` for each response. Authorization expires when the response finishes or is cancelled, and a resumed conversation gets a fresh token. For warm Codex sessions, the loopback server stays bound and rejects requests between turns.

Refract passes the token through per-thread app-server configuration for Codex, the provider process environment for OpenCode, and ACP session parameters for Antigravity. The token stays out of Refract chat and project configuration.

### MCP Tools

| Tool | Behavior |
| --- | --- |
| `project_list` | Lists files directly in the active project. |
| `project_read` | Reads an active project file and returns its full-file hash for editing. Use `nextOffset` to page through a file or continue an exact-match `find` search. |
| `project_read_many` | Reads up to eight independent files in one call. |
| `project_edit` | Applies a replacement directly to a project file, then reads the saved result back. |
| `project_edit_many` | Edits up to eight independent files in one call and reports each file's result separately. |
| `project_set_engine` | Selects the fastest suitable engine from pdfLaTeX, XeLaTeX, and LuaLaTeX. The assistant checks the build after switching, and Project Info keeps the selection for future editor and assistant builds. |
| `build` | Calls the configured build interface directly. |
| `package_lookup` | Calls the configured package lookup directly. |
| `conversation_read` | Retrieves earlier messages from the stored full history in bounded pages. |

File operations avoid starting a shell for each call. Calls are serialized per response, including builds.

#### Edit guarantees

- Each replacement requires exactly one match. The assistant can edit directly when given the path and exact old text, or pass the SHA-256 from an earlier read to detect stale context.
- Use `additional` for up to seven more disjoint replacements against the same file contents. Refract validates all replacements before writing and saves atomically.
- Stale hashes, ambiguous passages, invalid UTF-8, binary or linked files, private paths, and files over 2 MiB return errors.
- Edits preserve UTF-8 BOMs and normalize pasted multiline text to CRLF in CRLF-only files. The provider's normal tools handle new files and other operations.

#### Security and shell behavior

- The server exposes project operations and bounded conversation retrieval. Arbitrary command execution is outside its scope.
- Codex automatically approves Refract's MCP tools for the active response and runs shell commands in `workspace-write`. With `allow_login_shell=false`, Codex skips shell profiles, so tools that depend on them should initialize their environment explicitly.
- OpenCode retains its own command execution behavior. Providers need Streamable HTTP MCP support, and Codex treats a failed Refract connection as a startup error.

## Response speed and diagnostics

- **Codex.** Refract can reuse a project-specific app-server between turns for up to five minutes of idle time. It unsubscribes the thread after each turn and stores the thread ID in chat history, so the next response can resume with fresh model settings and tool authorization. Switching or closing the project, changing the provider or connection mode, signing in or out, replacing the managed runtime, stopping a response, or a cancelled or failed turn discards the warm process. Exiting or restarting Refract also stops it.
- **Codex cancellation.** Refract sends a turn interrupt and waits up to five seconds. If the turn is still running, Refract terminates the process tree before taking the recovery snapshot.
- **OpenCode.** Refract starts a fresh process per response. Responses with Refract tools use a private standalone server with the current temporary connection. Before resuming, Refract clears the session's prior execution state so a stale claim cannot indefinitely queue the next turn. Global OpenCode service settings stay unchanged.

### Limits & Context Budgets

| Item | Limit |
| --- | --- |
| UTF-8 text attachment previews | 16 KiB per file, 32 KiB total |
| `project_read` | 16,000 characters by default, or up to 600 characters around the next exact match with `find` |
| `project_read_many` | 8,000 characters per file |
| `project_edit` | 2 MiB per file |
| Fresh or cross-provider conversations | Up to 32,000 characters of prior context. User requests are always sent in full. |
| Build logs | Last 12,000 characters by default, with an explicit truncation flag and adjustable `logLimit` |

Automatic builds may reuse a verified successful result when inputs and outputs still agree. The toolbar Compile button and `build(force=true)` request a fresh compilation.

The model picker's **Faster replies** shortcut explicitly selects a supported low/minimal reasoning effort. It does not change your saved choice until clicked; difficult requests can still use higher effort.
