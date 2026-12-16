// Verifies the OpenKnowledge MCP write path from an arbitrary container on
// the devbox-shared network (issue #129 acceptance 2). Raw JSON-RPC over
// streamable HTTP — no SDK — so every request/response lands as evidence
// files. The app admits only loopback Host headers, hence the Host rewrite
// (the same thing the caddy vhost block does).
//
// Usage (from a container with this file mounted at /client):
//   node /client/ok-mcp-verify.mjs <host> list
//   node /client/ok-mcp-verify.mjs <host> write
// Evidence JSON (request + response per step) is written to /evidence.
// The evidence carries live MCP session IDs (initialize response header) —
// credentials for the session they belong to. Redact them before committing
// any of it (see the copy step in docs/openknowledge-selfhost.md).
import http from "node:http";
import fs from "node:fs";

const targetHost = process.argv[2] || "openknowledge";
const mode = process.argv[3] || "list";
const port = 3312;
const hostHeader = `localhost:${port}`;
const evidenceDir = "/evidence";
let sessionId = null;
let nextId = 1;

function callMcp(payload) {
  return new Promise((resolve, reject) => {
    const body = JSON.stringify(payload);
    const headers = {
      Host: hostHeader,
      "Content-Type": "application/json",
      Accept: "application/json, text/event-stream",
      "Content-Length": Buffer.byteLength(body),
    };
    if (sessionId) {
      headers["mcp-session-id"] = sessionId;
    }
    const request = http.request(
      { host: targetHost, port, path: "/brain-mcp", method: "POST", headers },
      (response) => {
        let data = "";
        response.on("data", (chunk) => {
          data += chunk;
        });
        response.on("end", () =>
          resolve({ status: response.statusCode, headers: response.headers, body: data }),
        );
      },
    );
    request.on("error", reject);
    request.write(body);
    request.end();
  });
}

function parseReply(raw) {
  const frames = raw
    .split("\n")
    .filter((line) => line.startsWith("data: "))
    .map((line) => JSON.parse(line.slice(6)));
  if (frames.length > 0) {
    return frames;
  }
  try {
    return [JSON.parse(raw)];
  } catch {
    return [{ raw }];
  }
}

async function rpc(step, method, params, isNotification = false) {
  const payload = isNotification
    ? { jsonrpc: "2.0", method, params }
    : { jsonrpc: "2.0", id: nextId++, method, params };
  const stem = `${evidenceDir}/${step}-${method.replaceAll("/", "-")}`;
  fs.writeFileSync(`${stem}-request.json`, JSON.stringify(payload, null, 2));
  const reply = await callMcp(payload);
  if (reply.headers["mcp-session-id"]) {
    sessionId = reply.headers["mcp-session-id"];
  }
  const parsed = parseReply(reply.body);
  fs.writeFileSync(
    `${stem}-response.json`,
    JSON.stringify(
      { status: reply.status, sessionId: reply.headers["mcp-session-id"] ?? null, body: parsed },
      null,
      2,
    ),
  );
  console.log(`${step} ${method} -> HTTP ${reply.status}`);
  if (!isNotification) {
    const failure = parsed.find((frame) => frame.error);
    if (failure) {
      console.error(JSON.stringify(failure.error));
      process.exit(2);
    }
  }
  return parsed;
}

function resultOf(frames) {
  return frames.find((frame) => frame.result)?.result;
}

async function main() {
  await rpc("01-initialize", "initialize", {
    protocolVersion: "2025-03-26",
    capabilities: {},
    clientInfo: { name: "ks-mcp-verify", version: "1" },
  });
  await rpc("02-initialized", "notifications/initialized", {}, true);
  const listed = await rpc("03-tools-list", "tools/list", {});
  const tools = resultOf(listed)?.tools ?? [];
  console.log(`tools: ${tools.map((tool) => tool.name).join(", ")}`);

  if (mode === "list") {
    return;
  }

  const pick = (pattern) => tools.filter((tool) => pattern.test(tool.name)).map((tool) => tool.name);
  const createTools = pick(/create/i);
  const updateTools = pick(/update|edit|rename/i);
  const commentTools = pick(/comment/i);
  console.log(`create candidates: ${createTools.join(", ") || "none"}`);
  console.log(`update candidates: ${updateTools.join(", ") || "none"}`);
  console.log(`comment candidates: ${commentTools.join(", ") || "none"}`);
  fs.writeFileSync(
    `${evidenceDir}/04-tools-catalog.json`,
    JSON.stringify(tools.map((tool) => ({ name: tool.name, description: tool.description })), null, 2),
  );

  // The write path (issue #129 acceptance 2): create page, update page,
  // comment (the question carrier). exec is bash against the brain;
  // comments threads ride on the brain-relative path.
  const call = (name, args, step) => rpc(step, "tools/call", { name, arguments: args });

  const pageBody = [
    "# KS-2 MCP write-path canary",
    "",
    "Created by scripts/ok-mcp-verify.mjs from another container on",
    "devbox-shared, against the self-hosted OpenKnowledge brain",
    "(activity-daemon issue #129).",
    "",
  ].join("\n");
  const created = await call(
    "exec",
    { command: "mkdir -p research && cat > research/ks2-canary.md", stdin: pageBody, summary: "KS-2 canary page created over MCP" },
    "05-exec-create",
  );
  console.log("create:", JSON.stringify(resultOf(created)).slice(0, 300));

  const readback = await call("exec", { command: "cat research/ks2-canary.md" }, "06-exec-readback");
  console.log("readback:", JSON.stringify(resultOf(readback)).slice(0, 300));

  await call(
    "exec",
    { command: "printf '%s\\n' '' '- Updated by MCP write-path verification (issue #129).' >> research/ks2-canary.md", summary: "KS-2 canary page updated over MCP" },
    "07-exec-update",
  );
  const updated = await call("exec", { command: "cat research/ks2-canary.md" }, "08-exec-readback-after-update");
  console.log("after update:", JSON.stringify(resultOf(updated)).slice(0, 400));

  const thread = await call(
    "comments",
    {
      op: {
        kind: "create",
        path: "research/ks2-canary.md",
        target: { kind: "document" },
        visibility: "shared",
        body: "KS-2 verification thread (question carrier): this page was created, updated and commented over MCP from another devbox-shared container. Safe to archive after acceptance.",
      },
    },
    "09-comment-create",
  );
  console.log("comment thread:", JSON.stringify(resultOf(thread)).slice(0, 300));

  const threads = await call("comments", { op: { kind: "list", path: "research/ks2-canary.md" } }, "10-comment-list");
  console.log("threads on page:", JSON.stringify(resultOf(threads)).slice(0, 500));
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
