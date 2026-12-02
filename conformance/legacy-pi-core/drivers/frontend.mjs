export function parseNdjsonLines(stdout) {
  const lines = String(stdout ?? "")
    .split(/\r?\n/u)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
  const records = [];
  let invalidCount = 0;
  for (const line of lines) {
    try {
      const parsed = JSON.parse(line);
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        records.push(parsed);
      } else {
        invalidCount += 1;
      }
    } catch {
      invalidCount += 1;
    }
  }
  return {
    lines,
    records,
    allLinesValidJson: lines.length > 0 && invalidCount === 0,
  };
}

export function detectProtocolLeak(text) {
  const raw = String(text ?? "");
  return (
    raw.includes('"type":"agent_start"') ||
    raw.includes('"type":"response"') ||
    raw.includes('"jsonrpc":"2.0"')
  );
}

export function extractAssistantTextFromRecords(records) {
  const parts = [];
  for (const rec of records) {
    if (rec?.type === "message_end" && rec.message?.role === "assistant") {
      const content = rec.message.content;
      if (typeof content === "string") {
        parts.push(content);
      } else if (Array.isArray(content)) {
        for (const block of content) {
          if (block?.type === "text" && typeof block.text === "string") {
            parts.push(block.text);
          }
        }
      }
    }
  }
  return parts.join("");
}

export function checkMonotonicLifecycle(records) {
  const types = records.map((r) => r?.type).filter((t) => typeof t === "string");
  const idxAgentStart = types.indexOf("agent_start");
  const idxTurnStart = types.indexOf("turn_start");
  const idxTurnEnd = types.lastIndexOf("turn_end");
  const idxAgentEnd = types.lastIndexOf("agent_end");
  return (
    idxAgentStart >= 0 &&
    idxTurnStart > idxAgentStart &&
    idxTurnEnd > idxTurnStart &&
    idxAgentEnd > idxTurnEnd
  );
}
