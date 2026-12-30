# Antigravity support

Antigravity is an experimental Agent Portal backend. The launcher
runs `localharness` through the typed `antigravity-codes` SDK. Agent selection,
scheduling, installation, model selection, transcript rendering and usage
metrics are integrated with the existing session machinery.

## Runtime and identity

Each turn launches the harness with the Portal session UUID as its cascade ID
and persistent storage under the user's Portal data directory. Before sending
input, Portal verifies that the harness returned that exact ID. Missing or
mismatched IDs fail delivery rather than attaching input to another conversation.
Replayed initialization history warms the step assembler without duplicating
transcript rows. Active steps are ephemeral; completed steps are durable.
The wire envelopes are `antigravity_event` and `antigravity_turn_completed`.

At the end of a turn, Portal asks the SDK to shut down the harness. This is
bounded to five seconds, inside the agent's eight-second graceful-stop window.
A timeout or SDK error emits a visible error and marks normal turn completion
as unsuccessful. Closing the command channel stops queued work from launching
another harness. Shutdown success is the SDK's result, not an independent
on-disk persistence audit: the SDK currently tolerates a closed stream while
waiting for its session-end acknowledgement.

## Installation and authentication

The Computers tab installs the PyPI wheel's harness and version metadata together
and links `~/.local/bin/localharness` to the executable. The launcher reads the
version from that wheel. For an older standalone Portal install that shows
“Version unavailable”, update the launcher and select **Reinstall** in Computers.
Discovery uses `ANTIGRAVITY_HARNESS_PATH` or `localharness` on `PATH`.

The default model is `gemini-flash-latest`; the model selector and `--model`
argument configure other supported models. Credential probing recognizes
Gemini API-key configuration and Vertex configuration. This checks local
configuration presence; it does not prove that a provider will accept the
credentials. Configure credentials on the machine running the launcher.

## Safety boundary

Portal enables the harness's built-in file editing, file creation, and shell
command tools by default. Workspace containment is enabled. Shell commands use
the harness's default execution settings on the launcher host. Portal denies
tool calls that would require Portal-side execution.

## Verification

`cargo test -p antigravity-session-lib` covers identity mismatch/missing IDs,
shutdown success/error/timeout, model and policy configuration, replay assembly
and metrics. Integration requires an installed harness and provider credentials;
unit tests do not spend provider credits or claim a live-provider smoke test.
