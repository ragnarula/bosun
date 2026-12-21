# ADR: A team model sets its reasoning effort, and compaction leaves room for the output budget

**Date:** 2026-12-21
**Author:** Raghav

## Context

A team model (`2026-12-06-team-model-connections.md`) maps a slot to a connection and a model name, with optional prices and output and thinking budgets. The thinking budget reaches only the Anthropic adapter. A model on an `openai` connection, such as DeepSeek, thinks by default at the provider's default effort, and a team cannot change it.

A thinking model counts its reasoning against the output budget. DeepSeek's own default output limit in thinking mode is 64K tokens, and 128K at its `max` effort. Bosun sent 32768 on every call that set no budget, so it gave DeepSeek half the room it gives itself.

The loop compacts the thread when the last call's input reaches a fixed count. That count was 95 percent of an assumed one-million-token window, which left 50,000 tokens for the next turn's new input and its whole output. An output budget of 64K does not fit in that room.

## Decision Drivers

- A team chooses how much each slot's model thinks, because the right effort depends on the model and the work, and the providers give no advice for agents.
- The next request must fit in the context window with the turn's new input and the model's whole output budget.
- A provider's own default must apply when the team sets nothing.

## Options Considered

- **A temperature per team model.** Rejected: DeepSeek ignores `temperature` in thinking mode, which is its default.
- **An effort on the slot in `serve.toml` only.** Rejected: the efforts a model takes depend on the model the team chose. `deepseek-v4-pro` takes `max`, and some older models do not.
- **An effort per team model (chosen).** It sits beside the thinking budget, which is the same kind of choice for Anthropic.
- **Leave `max_tokens` out of OpenAI-style requests.** Rejected: some providers have a small default, so their models would stop sooner than before.
- **A default output budget of 64K on `openai` connections (chosen).** Anthropic keeps 32768.
- **Keep the fixed compaction count.** Rejected: a request at the count with a 64K budget exceeds the window.
- **Compute the compaction count from the output budget (chosen).**

## Decision

`team_models.reasoning_effort` (migration `0007_message_times_and_effort.sql`) holds `none`, `low`, `high`, `max` or NULL. `ReasoningEffort` in `crates/bosun-common/src/types.rs` is the type. The team model route takes and returns it, and Setup, Models shows it as a row of buttons, Default and the four efforts, only for an `openai` connection. `provider_for` in `crates/bosun-agent/src/adapters.rs` takes the model's settings as `ModelSettings`. The OpenAI adapter sends the effort as `reasoning_effort` when it is set, and sends no field when it is not. Bosun does not check the effort against the model: the provider refuses one its model does not take, and the session shows the provider's error.

`OPENAI_DEFAULT_MAX_OUTPUT_TOKENS` is 65536. It applies to an `openai` connection when neither the team model nor the slot sets `max_output_tokens`. `DEFAULT_MAX_OUTPUT_TOKENS`, 32768, still applies to `anthropic`.

`compact_at_input_tokens` in `crates/bosun-agent/src/agent_loop.rs` gives the input count at which the next turn compacts: the context window less the model's output budget and `NEXT_TURN_INPUT_RESERVE`, 32768 tokens. `LoopDeps.compact_at_input_tokens` caps it. The control plane passes the window, and a test passes a small count. The context note in the transcript states the computed count.

## Consequences

- A team can make a slot think more on hard work or less on cheap work.
- A slot set to `max` on a model that does not take it fails every call until the team changes it.
- An `openai` model that rejects a 65536 `max_tokens` fails until the team sets a lower output budget for it.
- Sessions compact earlier: at 934,464 input tokens with a 32768 budget, and at 901,696 with 65536.
- Compaction still assumes a one-million-token window for every model. A model with a smaller window reaches the provider's limit before Bosun compacts.
- Compaction and summary calls send the same effort as the slot. At a high effort a thinking model may spend their 2048-token budget on reasoning.

## Revisit When

- Bosun learns each model's context window, so compaction can use it.
- A provider publishes the efforts each model takes in a form Bosun can read, so Setup can offer only those.
- Compaction or summary calls come back empty because reasoning used their budget.
