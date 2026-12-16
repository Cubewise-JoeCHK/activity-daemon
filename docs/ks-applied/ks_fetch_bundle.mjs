#!/usr/bin/env node
// Hub bundle fetch + mechanical digest for the knowledge secretary daily
// loop (issue #130). Fetches ONE day's semantic bundle from the hub
// (KS-1, GET /api/secretary/bundle/{day}), stores the raw JSON verbatim,
// and renders a digest that the gateway agent reads for its judgment pass.
//
// The digest is MECHANICAL ONLY: rows are counted, grouped and laid out,
// never reworded. Window titles, frame activities/evidence and meeting
// transcripts are copied byte-for-byte (the verbatim discipline of
// timesheet-secretary #28 applies to the pipeline too); the only cuts are
// explicit truncation markers. Judgment happens in the agent, never here.
//
// Usage:
//   ks_fetch_bundle.mjs <YYYY-MM-DD> [outdir]
//
// Endpoint: KS_HUB_BASE_URL (default http://hub.joechowhk.internal).
// Output: <outdir>/bundle.json (raw), <outdir>/digest.md, and one JSON
// stats line on stdout. Exit 0 = valid bundle; anything else = failure
// (the caller must not fabricate material - see the skill instructions).
import http from "node:http";
import fs from "node:fs";
import path from "node:path";

const HUB_BASE = process.env.KS_HUB_BASE_URL || "http://hub.joechowhk.internal";
const TRANSCRIPT_CAP_CHARS = 24000;
const WINDOW_GROUP_CAP = 400;
const FRAME_CAP = 300;

function fail(message) {
  process.stderr.write(`ks_fetch_bundle: ${message}\n`);
  process.exit(2);
}

function fetchUrl(url) {
  return new Promise((resolve, reject) => {
    const url_ = new URL(url);
    http
      .get({ host: url_.hostname, port: url_.port || 80, path: url_.pathname + url_.search }, (response) => {
        let data = "";
        response.on("data", (chunk) => {
          data += chunk;
        });
        response.on("end", () => resolve({ status: response.statusCode, body: data }));
      })
      .on("error", reject)
      .setTimeout(30000, function () {
        this.destroy(new Error(`request timed out after 30s: ${url}`));
      });
  });
}

function hhmm(rfc3339) {
  // Display helper for grouped window rows only: the clock time as stored
  // (rows share the recorder's offset). Raw strings stay verbatim elsewhere.
  const match = /T(\d{2}:\d{2})/.exec(rfc3339);
  return match ? match[1] : rfc3339;
}

function durationSeconds(start, end) {
  const from = Date.parse(start);
  const to = Date.parse(end);
  if (Number.isNaN(from) || Number.isNaN(to) || to <= from) return 0;
  return Math.round((to - from) / 1000);
}

function humanDuration(totalSeconds) {
  const minutes = Math.round(totalSeconds / 60);
  if (minutes < 60) return `${minutes}m`;
  return `${Math.floor(minutes / 60)}h${String(minutes % 60).padStart(2, "0")}m`;
}

function windowGroups(sessions) {
  const groups = new Map();
  let emptyRows = 0;
  let emptySeconds = 0;
  for (const session of sessions) {
    const app = typeof session.data?.app === "string" ? session.data.app : "";
    const title = typeof session.data?.title === "string" ? session.data.title : "";
    if (app.length === 0 && title.length === 0) {
      emptyRows += 1;
      emptySeconds += durationSeconds(session.start, session.end);
      continue;
    }
    const key = `${app}\u0000${title}`;
    const group = groups.get(key) ?? {
      app,
      title,
      rows: 0,
      totalSeconds: 0,
      firstStart: session.start,
      lastEnd: session.end,
    };
    group.rows += 1;
    group.totalSeconds += durationSeconds(session.start, session.end);
    if (session.start < group.firstStart) group.firstStart = session.start;
    if (session.end > group.lastEnd) group.lastEnd = session.end;
    groups.set(key, group);
  }
  const list = [...groups.values()].sort((a, b) => b.totalSeconds - a.totalSeconds);
  return { list, emptyRows, emptySeconds };
}

function frameLine(index, frame) {
  const data = frame.data ?? {};
  const clock = hhmm(frame.ts ?? "");
  const category = data.category ?? "(no category)";
  const confidence = typeof data.confidence === "number" ? data.confidence.toFixed(2) : "?";
  const parts = [`[F${String(index).padStart(2, "0")}] ${clock} ${category} (${confidence})`];
  if (typeof data.activity === "string" && data.activity.length > 0) {
    parts.push(`activity: ${data.activity}`);
  }
  if (typeof data.evidence === "string" && data.evidence.length > 0) {
    parts.push(`evidence: ${data.evidence}`);
  }
  return `- ${parts.join(" | ")}`;
}

function meetingSection(index, meeting) {
  const lines = [];
  const span =
    meeting.start && meeting.end
      ? `${meeting.start} -> ${meeting.end} (${humanDuration(durationSeconds(meeting.start, meeting.end))})`
      : `${meeting.start} -> (no in-day end)`;
  lines.push(`### [M${index}] ${span}${meeting.device ? ` device=${meeting.device}` : ""}`);
  if (typeof meeting.transcript === "string" && meeting.transcript.length > 0) {
    const file = meeting.transcript_file ?? "(unnamed)";
    lines.push(`Transcript ${file}, ${meeting.transcript.length} chars:`);
    lines.push("");
    if (meeting.transcript.length <= TRANSCRIPT_CAP_CHARS) {
      lines.push(meeting.transcript);
    } else {
      lines.push(meeting.transcript.slice(0, TRANSCRIPT_CAP_CHARS));
      lines.push(
        `[... digest truncated the transcript at ${TRANSCRIPT_CAP_CHARS} chars - ` +
          `read bundle.json meetings[${index - 1}].transcript for the full text ...]`,
      );
    }
  } else {
    const reason = meeting.transcript_error
      ? `unreadable: ${meeting.transcript_error}`
      : "no transcript in the bundle (transcript_file null)";
    lines.push(`Transcript: none (${reason}).`);
  }
  return lines.join("\n");
}

function buildDigest(bundle, hubUrl) {
  const lines = [];
  const generatedAt = new Date().toISOString();
  lines.push(`# KS daily digest - ${bundle.day}`);
  lines.push("");
  lines.push(`Source: GET ${hubUrl} (raw copy beside this file: bundle.json)`);
  lines.push(`Digest generated: ${generatedAt} (mechanical copy - titles, activities,`);
  lines.push("evidence and transcripts below are verbatim from the hub bundle).");
  lines.push("");
  lines.push(`## Frame analyses (${bundle.frame_analyses.length})`);
  lines.push("");
  const framesShown = bundle.frame_analyses.slice(0, FRAME_CAP);
  framesShown.forEach((frame, index) => lines.push(frameLine(index + 1, frame)));
  if (bundle.frame_analyses.length > framesShown.length) {
    lines.push(
      `[... ${bundle.frame_analyses.length - framesShown.length} later frame analyses omitted from ` +
        `the digest (digest cap ${FRAME_CAP}) - full rows in bundle.json ...]`,
    );
  }
  lines.push("");
  const { list, emptyRows, emptySeconds } = windowGroups(bundle.window_sessions);
  const shown = list.slice(0, WINDOW_GROUP_CAP);
  lines.push(
    `## Window sessions (${bundle.window_sessions.length} rows, ` +
      `${list.length} distinct app+title, ${emptyRows} empty-title rows ` +
      `(${humanDuration(emptySeconds)}))`,
  );
  lines.push("");
  for (const group of shown) {
    const label = group.app.length > 0 ? `${group.app} | ${group.title}` : `(no app) | ${group.title}`;
    lines.push(
      `- ${group.rows}x ${humanDuration(group.totalSeconds)} ` +
        `[${hhmm(group.firstStart)}-${hhmm(group.lastEnd)}] ${label}`,
    );
  }
  if (list.length > shown.length) {
    lines.push(
      `[... ${list.length - shown.length} more distinct app+title groups omitted from the ` +
        `digest (lowest total time) - full rows in bundle.json ...]`,
    );
  }
  lines.push("");
  lines.push(`## Meetings (${bundle.meetings.length})`);
  lines.push("");
  bundle.meetings.forEach((meeting, index) => lines.push(meetingSection(index + 1, meeting)));
  return lines.join("\n") + "\n";
}

function statsLine(bundle) {
  return JSON.stringify({
    day: bundle.day,
    frame_analyses: bundle.frame_analyses.length,
    window_sessions: bundle.window_sessions.length,
    meetings: bundle.meetings.length,
    transcripts: bundle.meetings.filter((meeting) => typeof meeting.transcript === "string" && meeting.transcript.length > 0).length,
  });
}

async function main() {
  const day = process.argv[2];
  if (!day || !/^\d{4}-\d{2}-\d{2}$/.test(day)) {
    fail("usage: ks_fetch_bundle.mjs <YYYY-MM-DD> [outdir]");
  }
  const hubUrl = `${HUB_BASE}/api/secretary/bundle/${day}`;
  const reply = await fetchUrl(hubUrl);
  if (reply.status !== 200) {
    fail(`hub answered HTTP ${reply.status} for ${hubUrl} (body: ${reply.body.slice(0, 200)})`);
  }
  let bundle;
  try {
    bundle = JSON.parse(reply.body);
  } catch {
    fail(`hub body is not valid JSON for ${hubUrl} (first bytes: ${reply.body.slice(0, 120)})`);
  }
  const shapeOk =
    bundle && bundle.day === day && Array.isArray(bundle.frame_analyses)
    && Array.isArray(bundle.window_sessions) && Array.isArray(bundle.meetings);
  if (!shapeOk) {
    fail(`hub JSON does not match the bundle contract for ${day} (keys: ${bundle ? Object.keys(bundle).join(",") : "null"})`);
  }

  const outDir = process.argv[3]
    ? path.resolve(process.argv[3])
    : path.resolve(import.meta.dirname, "..", "..", "..", "memory", "knowledge-secretary", day);
  fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(path.join(outDir, "bundle.json"), reply.body);
  const digest = buildDigest(bundle, hubUrl);
  fs.writeFileSync(path.join(outDir, "digest.md"), digest);
  process.stdout.write(
    JSON.stringify({ ok: true, outDir, digest: path.join(outDir, "digest.md"), stats: JSON.parse(statsLine(bundle)) }) + "\n",
  );
}

main().catch((error) => fail(error.message));
