# Provider Transcript Frame Fixtures

Raw JSON frames representing the payloads Portal stores in `messages.content`,
emits over WebSocket (`LivePreview` / `TurnMetrics`), and renders for Muse and
Antigravity sessions.

## Provenance

- **Muse (`muse/*.json`)**: Derived verbatim from live `muse exec --json`
  captures shipped in `muse-codes` (`meta_tool_use_1_0_1.jsonl`,
  `meta_tool_use.jsonl`, `meta_subagents.jsonl`, `echo_basic_1_4_11.jsonl`) and
  wrapped in Portal's `MuseClassifier` wire envelope (`"type": "muse_record"` /
  `"type": "muse_decode_error"`).
- **Antigravity (`antigravity/*.json`)**: Derived verbatim from live
  `localharness` captures shipped in `antigravity-codes` (`0xx` error session,
  `1xx` thinking/reply session, `2xx` `listDirectory`/`viewFile` tool session,
  plus descriptor-verified `runCommand`/`editFile` steps) and wrapped in
  Portal's `antigravity-session-lib` wire envelope
  (`"type": "antigravity_event"` / `"type": "antigravity_turn_completed"`).

## Category Coverage

| Category | Muse | Antigravity |
| --- | --- | --- |
| Tool calls | `muse/tool_call_lifecycle.json` | `antigravity/tool_calls_and_results.json` |
| Tool results | `muse/tool_results.json` | `antigravity/tool_calls_and_results.json` |
| Errors | `muse/errors.json` | `antigravity/errors.json` |
| Thinking / status | `muse/thinking_and_status.json` + `reasoning_tokens` in `muse/usage_and_terminal.json` | `antigravity/thinking_and_reply.json` |
| Usage / terminal | `muse/usage_and_terminal.json` | `antigravity/usage.json` |

Note: Muse's wire protocol reports reasoning token counts in `run.usage`
(`models[].reasoning_tokens`) and model-stream phases in
`task.lifecycle.status` rather than emitting separate prose thinking blocks.
