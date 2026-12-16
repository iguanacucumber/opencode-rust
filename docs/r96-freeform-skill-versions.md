# R96 — MCP skill versioned approval + patch freeform lark wire metadata

Date: 2026-12-17. Base commit `03a2c5b`.

## Changes

- **MCP-origin skill versions and permission approval** (`src/mcp_runtime.rs`,
  `src/tools.rs`):
  - Each MCP prompt-backed skill carries an internal `sha256:<hex>` version
    computed over length-prefixed server name, prompt URI
    (`mcp://<server>/prompts/<name>`) and the canonical prompt listing entry.
    The digest stays internal (public `/api/skill` skill rows are unchanged).
  - `skill_permission_approval` follows upstream `Skill.approval`: MCP-origin
    skills assert resources `[id, id@version]` and save candidates
    `[id@version]`; filesystem skills keep `[id]` resources/save. The `skill`
    permission request resolves the catalog for the session directory.
- **Patch freeform metadata and provider custom-tool wire shapes**
  (`src/types.rs`, `src/patch_tool.rs`, `src/providers/freeform.rs`,
  `src/providers/{mod,config_provider,go,openrouter}.rs`, `src/config.rs`,
  `src/catalog.rs`):
  - `ToolDef` gains optional `freeform` metadata; the native `patch` tool
    carries `{type: "lark", grammar: PATCH_GRAMMAR}` using upstream's
    `patch-grammar.txt`.
  - Model capability normalization/catalog synthesis preserves
    `freeform: ["text" | "regex" | "lark"]` (public model schema array, plus
    the AI-internal nested shape accepted by provider resolution).
  - When a model advertises `lark`, `patch` resolves to a custom tool:
    Chat Completions `{type:"custom", custom:{name, description,
    format:{type:"grammar", grammar:{syntax:"lark", definition}}}}` and
    Responses `{type:"custom", name, description,
    format:{type:"grammar", syntax:"lark", definition}}`. Config chat/Azure/
    Bedrock-Mantle, Go chat/Responses and OpenRouter chat/Responses use these;
    Anthropic/Google/Bedrock and models without the capability keep JSON
    function tools.
  - Custom calls stream raw text on the wire and are re-encoded for internal
    execution as JSON argument fragments (`{"patchText":"<escaped raw>"}`,
    opening/escape/closing) in the stateful OpenAI Chat SSE parser, the
    buffered non-stream fallback, and stateful Responses parsers for both Go
    and OpenRouter. Custom calls closing at finish/`response.completed`/EOF
    settle as normal JSON tool inputs.
  - History replay lowers assistant calls to currently custom tools as Chat
    `{id, type:"custom", custom:{name, input}}` tool calls and Responses
    `custom_tool_call` / `custom_tool_call_output` items.

## Tests

- `src/providers/freeform.rs`: format resolution (public/nested capability
  shapes, incompatible fields), Chat/Responses tool wires, stream fragment
  round-trip, stateless call replay transform, Chat SSE custom stream closure.
- `src/providers/config_provider.rs`, `src/providers/go.rs`,
  `src/providers/openrouter.rs`: custom tool request bodies for Chat and
  Responses, replay items, and streaming custom Responses calls into JSON args.
- `src/config.rs`: native model capability normalization keeps valid `freeform`
  arrays.
- `src/mcp_runtime.rs`: deterministic length-prefixed version digest, metadata
  changes, and versioned approval resources/save for MCP vs plain id for local.
- `src/tools.rs`: `skill` permission request for local skill remains plain
  `[id]`/`[id]`.
- `tests/native_tools.rs`: real server with model capability `freeform:
  ["lark"]` receives `patch` as a custom lark tool, streams a custom call split
  across chunks, applies the file, and replays the assistant call as a custom
  tool call on the next request.
- `tests/local_mcp_runtime.rs`: real server with managed ask on
  `skill:*@sha256:*` shows an MCP skill permission request with resources
  `[mcp:devserver:greet, mcp:devserver:greet@sha256:<64hex>]` and save only the
  versioned resource; replying `always` saves that exact versioned resource
  and executes the skill.

## Remaining

- Multi-parameter freeform tools (upstream `// @options:` line, generated lark
  grammar and description) stay JSON tools here; only the single required
  string parameter shape (`patch`) is encoded as custom.
- MCP skills in this server are prompt-backed (`mcp:<server>:<prompt>`); their
  version digests the prompt listing manifest rather than upstream v2.5.1
  `skills/list` resource digests. A changed prompt body without a listing
  change (or changed call arguments) does not alter the digest.
- Prompt-loop permission enforcement still evaluates managed policies only;
  agent/session permission rulesets and saved-approval fallback remain the
  previously documented separate parity item.
