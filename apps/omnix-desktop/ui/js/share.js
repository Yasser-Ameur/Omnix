// Share: the header's More menu copies a session's
// transcript as Markdown or saves it to a `.md` file. Drawn from the log
// items, never from the screen, so a folded card or a lazy row still
// exports whole. A share link is out of scope: Omnix serves loopback only,
// so there is no host a link could point at.

// The tool input field that says what a call touched, as a row's chip does.
function callSubject(input = {}) {
  for (const key of ["command", "file_path", "path", "pattern", "url", "query", "description"]) {
    if (typeof input[key] === "string" && input[key].trim()) return input[key].trim();
  }
  return "";
}

// One fenced block that no backtick run inside `text` can close early.
function fence(text) {
  const longest = Math.max(2, ...(text.match(/`+/g) ?? []).map((run) => run.length));
  const marks = "`".repeat(longest + 1);
  return `${marks}\n${text}\n${marks}`;
}

// How many of a result's lines a share keeps.
const RESULT_LINES = 3;

// A result's text: a plain string, a command's stdout and stderr, a
// reader's `content`, an MCP result's text blocks, else its JSON.
function resultText(content) {
  if (content == null) return "";
  if (typeof content === "string") return content;
  if (Array.isArray(content)) {
    return content.map((b) => (typeof b === "string" ? b : (b?.text ?? ""))).filter(Boolean).join("\n");
  }
  if (typeof content.stdout === "string" || typeof content.stderr === "string") {
    return [content.stdout, content.stderr].filter((s) => typeof s === "string" && s.trim()).join("\n");
  }
  for (const key of ["content", "text", "output"]) {
    if (typeof content[key] === "string") return content[key];
  }
  return JSON.stringify(content);
}

// A result, compact: `result: <its one line>`, or its first lines fenced
// with how many more there were; `result (failed)` for an error.
function resultLine(data) {
  const label = data.is_error ? "result (failed):" : "result:";
  const lines = resultText(data.content).replace(/\s+$/, "").split("\n");
  if (lines.length === 1) return lines[0].trim() ? `${label} ${lines[0].trim()}` : `${label} no output`;
  const kept = lines.slice(0, RESULT_LINES).join("\n");
  const more = lines.length - RESULT_LINES;
  return `${label}\n\n${fence(kept)}${more > 0 ? `\n\n… ${more} more lines` : ""}`;
}

// The transcript as Markdown: the title, then each user message, each
// reply's text, each tool call and its result's first lines, in log order.
// A steer reads as the user's own words; event only items (deltas, usage,
// routes) are left out, a running command's `tool.delta` output included,
// since its result holds the same output whole.
export function transcriptMarkdown(items, title) {
  const out = [`# ${title || "Omnix session"}`];
  for (const entry of items ?? []) {
    const data = entry.data ?? {};
    switch (entry.item) {
      case "user":
        if (typeof data.text === "string" && data.text.trim()) {
          out.push(`## You\n\n${data.text.trim()}`);
        }
        break;
      case "assistant": {
        const text = (data.content ?? [])
          .filter((b) => b.type === "text" && typeof b.text === "string")
          .map((b) => b.text.trim())
          .filter(Boolean)
          .join("\n\n");
        if (text) out.push(`## Omnix\n\n${text}`);
        break;
      }
      case "tool.result":
        out.push(resultLine(data));
        break;
      case "tool.call": {
        const subject = callSubject(data.input);
        out.push(subject.includes("\n") ? `**${data.name}**\n\n${fence(subject)}` : `**${data.name}** ${subject ? `\`${subject}\`` : ""}`.trim());
        break;
      }
      default:
        break;
    }
  }
  return `${out.join("\n\n")}\n`;
}

// A file name for the export: the title's words, else the session id.
export function exportName(title, id) {
  const words = (title ?? "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 60);
  return `${words || `omnix-${id ?? "session"}`}.md`;
}

// Saves `text` as `name` through the webview's own download, which the
// app hands to the system's Downloads folder.
export function saveMarkdown(text, name) {
  const url = URL.createObjectURL(new Blob([text], { type: "text/markdown" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  document.body.appendChild(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 0);
}
