#!/usr/bin/env node
// OpenKnowledge MCP client for the knowledge secretary skill (issue #130).
// One command = one short-lived MCP session against the brain server.
//
// The surface is deliberately write-limited: read (cat/ls/search/threads),
// create/update (write/append), move (mv) and comment (create/reply/status)
// only. There is no rm, no trash, no comment delete, no version restore -
// the loop cannot delete brain content through this tool (design D5).
//
// Usage (node is the gateway image's bundled runtime):
//   ks_mcp.mjs cat <path>                        print a brain file
//   ks_mcp.mjs ls [path]                         list a brain folder
//   ks_mcp.mjs search <query>                    full-text brain search
//   ks_mcp.mjs write <path>                      create/overwrite (stdin = body)
//   ks_mcp.mjs append <path>                     append (stdin = body)
//   ks_mcp.mjs mv <from> <to>                    move/merge/archive (relinks links)
//   ks_mcp.mjs threads [open|resolved]           list comment threads (whole brain)
//   ks_mcp.mjs comments <path>                   list one page's threads
//   ks_mcp.mjs comment-doc <path>                start a document thread (stdin = body)
//   ks_mcp.mjs comment-passage <path> <quote> [prefix] [suffix]
//                                                start a passage thread (stdin = body)
//   ks_mcp.mjs comment-reply <threadId>          reply in a thread (stdin = body)
//   ks_mcp.mjs comment-status <threadId> <open|resolved>
//
// Endpoint: KS_OK_MCP_URL (default http://openknowledge:3312/brain-mcp).
// The brain server admits only a loopback Host header, so the Host header
// is always rewritten to localhost:3312 (the same thing the caddy vhost
// does - see docs/openknowledge-selfhost.md, defense 3).
import http from "node:http";
import fs from "node:fs";

const MCP_URL = process.env.KS_OK_MCP_URL || "http://openknowledge:3312/brain-mcp";
const CLIENT_NAME = "knowledge-secretary";

function fail(code, message) {
  process.stderr.write(`ks_mcp: ${message}\n`);
  process.exit(code);
}

const [command, ...args] = process.argv.slice(2);

function requireArgs(names) {
  if (args.length < names.length) {
    fail(2, `usage: ${command} ${names.join(" ")}${command.startsWith("comment") ? " (body on stdin where noted)" : ""}`);
  }
}

// Brain-relative path guard: no absolute paths, no `..` escape, no trailing
// slash - every path this tool touches stays inside the brain tree.
function brainPath(raw, argName) {
  if (raw.startsWith("/")) fail(2, `${argName} must be brain-relative (no leading /): ${raw}`);
  if (raw.split("/").includes("..")) fail(2, `${argName} must not contain ..: ${raw}`);
  const clean = raw.replace(/\/+$/, "");
  if (clean.length === 0) fail(2, `${argName} must not be empty`);
  return clean;
}

function shellQuote(value) {
  return `'${value.replaceAll("'", "'\\''")}'`;
}

function readStdin() {
  try {
    return fs.readFileSync(0, "utf8");
  } catch {
    return "";
  }
}

function callMcp(payload, sessionId) {
  return new Promise((resolve, reject) => {
    const url = new URL(MCP_URL);
    const body = JSON.stringify(payload);
    const headers = {
      Host: `localhost:${url.port || 3312}`,
      "Content-Type": "application/json",
      Accept: "application/json, text/event-stream",
      "Content-Length": Buffer.byteLength(body),
    };
    if (sessionId) {
      headers["mcp-session-id"] = sessionId;
    }
    const request = http.request(
      { host: url.hostname, port: url.port || 3312, path: url.pathname, method: "POST", headers },
      (response) => {
        let data = "";
        response.on("data", (chunk) => {
          data += chunk;
        });
        response.on("end", () => resolve({ status: response.statusCode, headers: response.headers, body: data }));
      },
    );
    request.on("error", reject);
    request.setTimeout(60000, () => request.destroy(new Error("MCP request timed out after 60s")));
    request.write(body);
    request.end();
  });
}

function parseReply(raw) {
  if (raw.trim().length === 0) {
    return [];
  }
  const lines = raw.split("\n").filter((line) => line.startsWith("data: "));
  if (lines.length > 0) {
    return lines.map((line) => JSON.parse(line.slice(6)));
  }
  return [JSON.parse(raw)];
}

async function rpc(method, params, isNotification = false) {
  const state = globalThis.__ksMcp;
  const payload = isNotification
    ? { jsonrpc: "2.0", method, params }
    : { jsonrpc: "2.0", id: state.nextId++, method, params };
  const reply = await callMcp(payload, state.sessionId);
  if (reply.headers["mcp-session-id"]) {
    state.sessionId = reply.headers["mcp-session-id"];
  }
  if (reply.status < 200 || reply.status >= 300) {
    fail(3, `MCP transport HTTP ${reply.status} for ${method}`);
  }
  const frames = parseReply(reply.body);
  if (isNotification) {
    return null;
  }
  const errorFrame = frames.find((frame) => frame.error);
  if (errorFrame) {
    fail(4, `MCP error for ${method}: ${JSON.stringify(errorFrame.error)}`);
  }
  const resultFrame = frames.find((frame) => frame.result);
  if (!resultFrame) {
    fail(3, `no result frame for ${method}`);
  }
  return resultFrame.result;
}

async function initialize() {
  globalThis.__ksMcp = { sessionId: null, nextId: 1 };
  await rpc("initialize", {
    protocolVersion: "2025-03-26",
    capabilities: {},
    clientInfo: { name: CLIENT_NAME, version: "1" },
  });
  await rpc("notifications/initialized", {}, true);
}

async function callTool(name, toolArgs) {
  const result = await rpc("tools/call", { name, arguments: toolArgs });
  if (result.isError) {
    fail(4, `tool ${name} failed: ${JSON.stringify(result.content)}`);
  }
  return result;
}

function printResult(result) {
  if (result.structuredContent !== undefined && result.structuredContent !== null) {
    process.stdout.write(JSON.stringify(result.structuredContent, null, 2) + "\n");
    return;
  }
  for (const block of result.content ?? []) {
    if (block.type === "text") {
      process.stdout.write(block.text + "\n");
    }
  }
}

async function execBrain(commandText, stdin) {
  const toolArgs = { command: commandText };
  if (stdin !== undefined && stdin.length > 0) {
    toolArgs.stdin = stdin;
  }
  return callTool("exec", toolArgs);
}

async function execStdout(commandText) {
  const result = await execBrain(commandText);
  if (result.structuredContent && typeof result.structuredContent.stdout === "string") {
    return result.structuredContent.stdout;
  }
  for (const block of result.content ?? []) {
    if (block.type === "text") {
      try {
        return JSON.parse(block.text).stdout ?? "";
      } catch {
        return block.text;
      }
    }
  }
  return "";
}

function uniqueHeredoc(body) {
  let delim = "KS_MCP_BODY_EOF";
  while (body.includes(delim)) delim += "X";
  return delim;
}

async function main() {
  await initialize();
  switch (command) {
    case "cat": {
      requireArgs(["<path>"]);
      printResult(await execBrain(`cat ${shellQuote(brainPath(args[0], "path"))}`));
      break;
    }
    case "ls": {
      const path = args.length > 0 ? brainPath(args[0], "path") : ".";
      printResult(await execBrain(`ls -la ${shellQuote(path)}`));
      break;
    }
    case "search": {
      requireArgs(["<query>"]);
      printResult(await callTool("search", { query: args.join(" ") }));
      break;
    }
    case "write": {
      requireArgs(["<path>"]);
      const path = brainPath(args[0], "path");
      const body = readStdin();
      if (body.length === 0) fail(2, "write needs the page body on stdin");
      const dir = path.includes("/") ? path.slice(0, path.lastIndexOf("/")) : ".";
      // Read + write in ONE exec command: the brain's overwrite-unread guard
      // only accepts a same-command read (a separate cat in another exec is
      // not enough). A missing file on read is tolerated (new pages).
      const delim = uniqueHeredoc(body);
      printResult(
        await execBrain(
          `cat ${shellQuote(path)} >/dev/null 2>&1; mkdir -p ${shellQuote(dir)} && cat > ${shellQuote(path)} <<'${delim}'\n${body}\n${delim}`,
        ),
      );
      break;
    }
    case "append": {
      requireArgs(["<path>"]);
      const path = brainPath(args[0], "path");
      const body = readStdin();
      if (body.length === 0) fail(2, "append needs the added text on stdin");
      const dir = path.includes("/") ? path.slice(0, path.lastIndexOf("/")) : ".";
      const delim = uniqueHeredoc(body);
      printResult(
        await execBrain(
          `cat ${shellQuote(path)} >/dev/null 2>&1; mkdir -p ${shellQuote(dir)} && cat >> ${shellQuote(path)} <<'${delim}'\n${body}\n${delim}`,
        ),
      );
      break;
    }
    case "mv": {
      requireArgs(["<from>", "<to>"]);
      const from = brainPath(args[0], "from");
      const to = brainPath(args[1], "to");
      const toDir = to.includes("/") ? to.slice(0, to.lastIndexOf("/")) : ".";
      // No-clobber: bash mv would silently overwrite an existing destination,
      // which is deletion in a no-delete tool. Refuse instead.
      const destState = await execStdout(
        `[ -e ${shellQuote(to)} ] && echo EXISTS || echo ABSENT`,
      );
      if (destState.includes("EXISTS")) {
        fail(4, `mv refused: destination already exists (no-delete posture): ${to}`);
      }
      printResult(
        await execBrain(`mkdir -p ${shellQuote(toDir)} && mv ${shellQuote(from)} ${shellQuote(to)}`),
      );
      break;
    }
    case "threads": {
      const listArgs = {};
      if (args.length > 0) {
        if (!["open", "resolved"].includes(args[0])) fail(2, "status must be open|resolved");
        listArgs.status = args[0];
      }
      printResult(await callTool("comments", { op: { kind: "list", ...listArgs } }));
      break;
    }
    case "comments": {
      requireArgs(["<path>"]);
      printResult(
        await callTool("comments", { op: { kind: "list", path: brainPath(args[0], "path") } }),
      );
      break;
    }
    case "comment-doc": {
      requireArgs(["<path>"]);
      const body = readStdin();
      if (body.trim().length === 0) fail(2, "comment body is required on stdin");
      printResult(
        await callTool("comments", {
          op: {
            kind: "create",
            path: brainPath(args[0], "path"),
            target: { kind: "document" },
            visibility: "shared",
            body,
          },
        }),
      );
      break;
    }
    case "comment-passage": {
      requireArgs(["<path>", "<quote>"]);
      const body = readStdin();
      if (body.trim().length === 0) fail(2, "comment body is required on stdin");
      const target = { kind: "text", quote: args[1] };
      if (args[2]) target.prefix = args[2];
      if (args[3]) target.suffix = args[3];
      printResult(
        await callTool("comments", {
          op: {
            kind: "create",
            path: brainPath(args[0], "path"),
            target,
            visibility: "shared",
            body,
          },
        }),
      );
      break;
    }
    case "comment-reply": {
      requireArgs(["<threadId>"]);
      const body = readStdin();
      if (body.trim().length === 0) fail(2, "reply body is required on stdin");
      printResult(
        await callTool("comments", { op: { kind: "create_message", threadId: args[0], body } }),
      );
      break;
    }
    case "comment-status": {
      requireArgs(["<threadId>", "<open|resolved>"]);
      if (!["open", "resolved"].includes(args[1])) fail(2, "status must be open|resolved");
      printResult(
        await callTool("comments", { op: { kind: "update", threadId: args[0], status: args[1] } }),
      );
      break;
    }
    default:
      fail(2, `unknown command: ${command} (see the usage block in the script header)`);
  }
}

main().catch((error) => {
  fail(3, error.message);
});
