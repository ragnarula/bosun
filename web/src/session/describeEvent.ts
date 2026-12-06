import type { Block, Event } from "../api/types";

/** One event of a session's Log as a label and a line of text. */
export function describeEvent(event: Event): { label: string; text: string } {
  switch (event.kind) {
    case "message":
      return {
        label: `${event.message.role} ${event.message.block.kind}`,
        text: blockText(event.message.block),
      };
    case "state":
      return {
        label: "state",
        text: event.interrupt_cause
          ? `${event.state} (${event.interrupt_cause})`
          : event.state,
      };
    case "permission":
      return { label: "permission", text: event.permission };
    case "persona":
      return { label: "persona", text: event.persona };
    case "model_call":
      return {
        label: "model call",
        text: [
          event.model,
          `${event.input_tokens ?? 0} in`,
          `${event.output_tokens ?? 0} out`,
          event.cost != null ? `$${event.cost.toFixed(4)}` : undefined,
        ]
          .filter(Boolean)
          .join(" · "),
      };
    case "activity":
      return {
        label: event.phase.replace(/_/g, " "),
        text: activityText(event),
      };
    case "todos":
      return { label: "tasks", text: `${event.items.length} tasks` };
    case "warning":
      return { label: "warning", text: event.text };
    case "error":
      return { label: "error", text: event.text };
    case "decision":
      return {
        label: "decision",
        text: `${event.decision.title} (${event.decision.made}, ${event.decision.state})`,
      };
  }
}

function blockText(block: Block): string {
  switch (block.kind) {
    case "text":
    case "summary":
    case "reasoning":
      return block.text;
    case "tool_call":
      return `${block.name} ${JSON.stringify(block.args)}`;
    case "tool_result":
      return `${block.name}${block.is_error ? " failed" : ""}: ${
        typeof block.content === "string"
          ? block.content
          : JSON.stringify(block.content)
      }`;
    case "ask":
      return block.questions.map((question) => question.message).join("\n");
    case "context_size":
      return `${block.tokens} of ${block.window} tokens`;
    case "context_cleared":
      return block.reason;
    case "child_event":
      return `${block.child_id} ${block.event_kind}: ${block.text}`;
  }
}

function activityText(event: Extract<Event, { kind: "activity" }>): string {
  switch (event.phase) {
    case "tool_started":
      return [event.name, event.target].filter(Boolean).join(" ");
    case "tool_finished":
      return `${event.name} ${event.ok ? "ok" : "failed"} in ${event.elapsed_ms} ms`;
    case "request_sent":
      return `${event.provider} ${event.model}`;
    case "first_token":
      return `${event.latency_ms} ms`;
    case "response_complete":
      return event.stop_reason;
    case "wake_dropped":
    case "empty_retry":
      return event.reason;
    case "compaction_started":
      return `${event.input_tokens} tokens`;
    case "compaction_finished":
      return `${event.retired_messages} messages retired`;
    case "wake_started":
      return "";
  }
}
