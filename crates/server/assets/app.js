/* activity-daemon hub UI — plain JS, no dependencies, no external fetches.
   Data sources: GET /api/machines, GET /api/calendar and the timesheet
   review APIs (/api/timesheet/*, issue #47) — all same origin. */

(() => {
  "use strict";

  const $ = (sel) => document.querySelector(sel);

  const state = {
    view: "machine",            // 'machine' | 'cal' | 'ts'
    machines: null,             // /api/machines payload
    selected: null,             // selected device name
    filter: "",                 // device list filter text
    monthAnchor: new Date(),    // mini-month month
    weekAnchor: startOfWeek(new Date()), // week grid Monday
    monthCal: null,             // month-range /api/calendar payload
    weekCal: null,              // week-range /api/calendar payload
    tsMonthAnchor: new Date(),  // timesheet day-list month
    tsDays: null,               // /api/timesheet/days payload
    tsSelectedDay: null,        // the day under review, YYYY-MM-DD
    tsDraft: null,              // /api/timesheet/draft?date= payload
    tsVocab: null,              // /api/timesheet/vocab payload
    tsQuestions: null,          // open questions payload
    tsStyle: null,              // /api/timesheet/style payload (issue #53)
    tsActive: null,             // /api/timesheet/active-projects payload (issue #69)
    tsActivePending: null,      // Set of checked projects not yet saved (survives re-filter)
    tsActiveSearch: "",         // active-projects panel filter text
    tsShowAllProjects: false,   // dropdown escape hatch: full vocabulary vs active set
    tsStyleAvailable: null,     // false once the style API 404s
    tsDirty: new Map(),         // draftId -> edited fields not yet saved
    nowTimer: null,
  };

  // ------------------------------------------------------------- utilities

  function esc(s) {
    return String(s ?? "").replace(/[&<>"']/g, (c) => ({
      "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
    }[c]));
  }

  function startOfWeek(d) {
    const x = new Date(d);
    x.setHours(0, 0, 0, 0);
    x.setDate(x.getDate() - ((x.getDay() + 6) % 7)); // Monday
    return x;
  }

  function addDays(d, n) {
    const x = new Date(d);
    x.setDate(x.getDate() + n);
    return x;
  }

  function isoDate(d) {
    return d.getFullYear() + "-" +
      String(d.getMonth() + 1).padStart(2, "0") + "-" +
      String(d.getDate()).padStart(2, "0");
  }

  function isoMonth(d) {
    return d.getFullYear() + "-" + String(d.getMonth() + 1).padStart(2, "0");
  }

  function fmtClock(rfc3339) {
    const t = new Date(rfc3339);
    if (isNaN(t)) return "";
    return String(t.getHours()).padStart(2, "0") + ":" + String(t.getMinutes()).padStart(2, "0");
  }

  function fmtDur(seconds) {
    const s = Math.max(0, Math.round(seconds || 0));
    if (s < 60) return s + " s";
    const m = Math.round(s / 60);
    if (m < 60) return m + " min";
    const h = Math.floor(m / 60);
    return h + " h " + (m % 60) + " m";
  }

  function fmtAge(seconds) {
    const s = Math.max(0, Math.round(seconds || 0));
    if (s < 60) return s + " s ago";
    const m = Math.floor(s / 60);
    if (m < 60) return m + " min ago";
    const h = Math.floor(m / 60);
    if (h < 24) return h + " h " + (m % 60) + " m ago";
    return Math.floor(h / 24) + " d ago";
  }

  function fmtBytes(bytes) {
    const b = Number(bytes || 0);
    if (b < 1024) return b + " B";
    const kb = b / 1024;
    if (kb < 1024) return kb.toFixed(0) + " KB";
    const mb = kb / 1024;
    if (mb < 1024) return mb.toFixed(mb < 10 ? 1 : 0) + " MB";
    return (mb / 1024).toFixed(mb / 1024 < 10 ? 1 : 0) + " GB";
  }

  async function fetchJSON(url) {
    const res = await fetch(url, { cache: "no-store" });
    if (!res.ok) throw Object.assign(new Error(url + " -> HTTP " + res.status), { status: res.status });
    return res.json();
  }

  async function sendJSON(url, method, body) {
    const res = await fetch(url, {
      method,
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!res.ok) throw new Error(method + " " + url + " -> HTTP " + res.status);
    return res.json();
  }

  // localStorage throws inside the AFFiNE embed-iframe sandbox (#121);
  // preferences then just stop persisting instead of crashing the page.
  function getPref(name) {
    try {
      return localStorage.getItem(name);
    } catch (err) {
      return null;
    }
  }

  function setPref(name, value) {
    try {
      if (value === null) localStorage.removeItem(name);
      else localStorage.setItem(name, value);
    } catch (err) { }
  }

  function showError(msg) {
    const el = $("#error-banner");
    el.textContent = "Cannot reach the hub API" + (msg ? ": " + msg : "");
    el.hidden = false;
  }

  function clearError() {
    $("#error-banner").hidden = true;
  }

  function presenceClass(ageS) {
    if (ageS == null) return "offline";
    if (ageS < 120) return "";
    if (ageS < 3600) return "away";
    return "offline";
  }

  function presenceWord(ageS) {
    if (ageS == null) return "No events";
    if (ageS < 120) return "Active";
    if (ageS < 3600) return "Away";
    return "Offline";
  }

  // ------------------------------------------------------------- data layer

  async function refreshMachines() {
    try {
      state.machines = await fetchJSON("/api/machines");
      clearError();
      const devices = state.machines.devices || [];
      if (!devices.some((d) => d.device === state.selected)) {
        // default to the freshest device, not just the first in the list
        const freshest = devices
          .slice()
          .sort((a, b) => (a.last_seen_age_s ?? Infinity) - (b.last_seen_age_s ?? Infinity));
        state.selected = freshest.length ? freshest[0].device : null;
      }
      if (state.view === "machine") renderMachineView();
    } catch (e) {
      showError(e.message);
    }
  }

  async function refreshCalendar() {
    const [mFrom, mTo] = monthRange(state.monthAnchor);
    const wFrom = state.weekAnchor;
    const wTo = addDays(state.weekAnchor, 6);
    try {
      const [monthCal, weekCal] = await Promise.all([
        fetchJSON(`/api/calendar?from=${isoDate(mFrom)}&to=${isoDate(mTo)}`),
        fetchJSON(`/api/calendar?from=${isoDate(wFrom)}&to=${isoDate(wTo)}`),
      ]);
      state.monthCal = monthCal;
      state.weekCal = weekCal;
      clearError();
      if (state.view === "cal") renderCalendarView();
    } catch (e) {
      showError(e.message);
    }
  }

  function refreshAll() {
    $("#refresh-btn").classList.add("spin");
    const jobs = [];
    if (state.view === "ts") {
      // Manual refresh only — the timesheet view never auto-refreshes, so
      // in-progress row edits are never clobbered.
      jobs.push(refreshTsDays(), refreshTsDay(), refreshTsQuestions(), refreshDayPlayer());
    } else {
      jobs.push(refreshMachines());
      if (state.view === "cal") jobs.push(refreshCalendar());
    }
    Promise.allSettled(jobs).finally(() => {
      setTimeout(() => $("#refresh-btn").classList.remove("spin"), 400);
    });
  }

  function monthRange(d) {
    return [new Date(d.getFullYear(), d.getMonth(), 1),
            new Date(d.getFullYear(), d.getMonth() + 1, 0)];
  }

  // ---------------------------------------------------------- view routing

  function viewFromHash() {
    if (location.hash.includes("calendar")) return "cal";
    if (location.hash.includes("timesheet")) return "ts";
    return "machine";
  }

  function showView(view) {
    state.view = view;
    $("#view-machine").classList.toggle("on", view === "machine");
    $("#view-cal").classList.toggle("on", view === "cal");
    $("#view-ts").classList.toggle("on", view === "ts");
    $("#rail-machine").classList.toggle("on", view === "machine");
    $("#rail-cal").classList.toggle("on", view === "cal");
    $("#rail-ts").classList.toggle("on", view === "ts");
    const hash = view === "cal" ? "calendar" : view === "ts" ? "timesheet" : "machine";
    history.replaceState(null, "", "#" + hash);
    if (view === "cal" && !state.weekCal) refreshCalendar();
    if (view === "machine" && !state.machines) refreshMachines();
    if (view === "ts") showTimesheet();
    if (view !== "ts") pauseDayPlayer();
  }

  // --------------------------------------------------------- machine view

  function deviceSubtitle(d) {
    return `${presenceWord(d.last_seen_age_s)} · last seen ${d.last_seen_age_s == null ? "never" : fmtAge(d.last_seen_age_s)} · ${d.events_today} events today`;
  }

  function renderMachineView() {
    renderHubCard();
    renderDeviceList();
    renderMachineMain();
    renderProfile();
  }

  function renderHubCard() {
    const hub = state.machines?.hub;
    const el = $("#hub-card");
    if (!hub) { el.innerHTML = '<div class="empty">Loading…</div>'; return; }
    const media = Object.values(hub.media_bytes || {}).reduce((a, b) => a + Number(b || 0), 0);
    el.innerHTML = `
      <div class="hc-name"><span class="dot-pres"></span>activity-hub</div>
      <div class="hc-sub">
        v${esc(hub.version)} · up ${fmtDur(hub.uptime_s)}<br>
        <b>${hub.events_total}</b> events · media <b>${fmtBytes(media)}</b>
      </div>`;
  }

  function renderDeviceList() {
    const el = $("#device-list");
    const devices = (state.machines?.devices || [])
      .filter((d) => d.device.toLowerCase().includes(state.filter));
    if (!devices.length) {
      el.innerHTML = '<div class="empty">' +
        (state.machines ? "No machines have reported yet." : "Loading…") + "</div>";
      return;
    }
    el.innerHTML = devices.map((d) => `
      <button class="list-item ${d.device === state.selected ? "on" : ""}" data-device="${esc(d.device)}">
        <span class="li-avatar">${esc(initials(d.device))}<span class="presence ${presenceClass(d.last_seen_age_s)}"></span></span>
        <span class="li-body">
          <span class="li-name">${esc(d.device)}</span>
          <span class="li-sub">${esc(deviceSubtitle(d))}</span>
        </span>
        <span class="li-meta">${fmtDur(d.active_today_s)}</span>
      </button>`).join("");
    el.querySelectorAll(".list-item").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.selected = btn.dataset.device;
        renderMachineView();
      });
    });
  }

  function initials(name) {
    const clean = String(name || "?").replace(/[^a-zA-Z0-9]/g, " ").trim();
    const parts = clean.split(/\s+/);
    return ((parts[0]?.[0] || "?") + (parts[1]?.[0] || "")).toUpperCase() || "?";
  }

  function selectedDevice() {
    return (state.machines?.devices || []).find((d) => d.device === state.selected) || null;
  }

  function renderMachineMain() {
    const headName = $("#chat-name");
    const headSub = $("#chat-sub");
    const main = $("#machine-main");
    const d = selectedDevice();
    if (!state.machines) { main.innerHTML = '<div class="empty">Loading…</div>'; return; }
    if (!d) {
      headName.textContent = "No machines yet";
      headSub.textContent = "";
      main.innerHTML = '<div class="empty">No device has ever sent events to this hub. Start a daemon with [sync] pointing here, then refresh.</div>';
      return;
    }
    headName.textContent = d.device;
    headSub.innerHTML = `<span class="dot-pres ${presenceClass(d.last_seen_age_s)}"></span> ` +
      `${presenceWord(d.last_seen_age_s)} · last seen ${d.last_seen_age_s == null ? "never" : fmtAge(d.last_seen_age_s)} · ${d.events_total} events total`;

    const fg = d.foreground;
    const mediaRows = Object.entries(state.machines.hub?.media_bytes || {});
    const mediaTile = mediaRows.length
      ? `<div class="tile"><div class="tk">Media stored (hub)</div><div class="tv">${fmtBytes(mediaRows.reduce((a, [, b]) => a + Number(b || 0), 0))}</div><div class="td">${mediaRows.map(([k, b]) => `${esc(k)} ${fmtBytes(b)}`).join(" · ")}</div></div>`
      : "";
    const fgTile = fg
      ? `<div class="tile"><div class="tk">Foreground</div><div class="tv">${esc(fg.app || "?")}</div><div class="td">${esc(fg.title || "")} · since ${fmtClock(fg.timestamp)}</div></div>`
      : '<div class="tile"><div class="tk">Foreground</div><div class="tv">—</div><div class="td">no window events yet</div></div>';

    const feed = (d.recent || []).map(feedItem).join("");
    main.innerHTML = `
      <div class="day-divider">Latest arrivals · newest first</div>
      <div class="msg">
        <div class="msg-avatar">AD</div>
        <div class="msg-body">
          <div class="msg-meta"><b>${esc(d.device)}</b><span class="stamp">status · as of ${fmtClock(state.machines.server_time)}</span></div>
          <div class="msg-card">
            <div class="mc-title">Daily status — ${new Date().toDateString()}, ${fmtClock(state.machines.server_time)}</div>
            <div class="tile-grid">
              <div class="tile"><div class="tk">Active today</div><div class="tv">${fmtDur(d.active_today_s)}</div><div class="td">window sessions, AFK excluded</div></div>
              ${fgTile}
              <div class="tile"><div class="tk">Last seen</div><div class="tv">${d.last_seen_age_s == null ? "never" : fmtAge(d.last_seen_age_s)}</div><div class="td">${esc(d.last_seen ? fmtClock(d.last_seen) : "")}</div></div>
              <div class="tile"><div class="tk">Events today</div><div class="tv">${d.events_today}</div><div class="td">${fmtDur(d.active_today_s)} active</div></div>
              <div class="tile"><div class="tk">Events total</div><div class="tv">${d.events_total}</div><div class="td">${Object.entries(d.buckets || {}).map(([k, v]) => `${esc(k)} ${v}`).join(" · ") || "—"}</div></div>
              ${mediaTile}
            </div>
          </div>
        </div>
      </div>
      ${feed || '<div class="empty">No recent events.</div>'}`;
  }

  function feedItem(ev) {
    const data = ev.data || {};
    let tag = ev.bucket;
    let text;
    if (ev.bucket === "window-watcher") {
      tag = "window";
      text = `<b>${esc(data.app || "?")}</b> · ${esc(data.title || "")} — ${fmtDur(ev.duration_s)}`;
    } else if (ev.bucket === "afk-watcher") {
      if (data.state !== "active") return ""; // paired marker, the span event is enough
      text = `Back from AFK · away ${fmtDur(ev.duration_s)}`;
    } else if (ev.bucket === "media") {
      tag = "media";
      text = `${esc(data.kind || "file")} · ${fmtBytes(data.bytes)} · <code>${esc(data.path || "")}</code>`;
    } else {
      const pairs = Object.entries(data).slice(0, 3)
        .map(([k, v]) => `${esc(k)}=${esc(String(v))}`).join(" · ");
      text = pairs || "—";
    }
    return `
      <div class="msg">
        <div class="msg-avatar">AD</div>
        <div class="msg-body">
          <div class="msg-text"><span class="tag">${esc(tag)}</span>${text}</div>
          <div class="msg-meta"><span class="stamp">${fmtClock(ev.timestamp)}</span></div>
        </div>
      </div>`;
  }

  function renderProfile() {
    const el = $("#profile-pane");
    const d = selectedDevice();
    if (!d) { el.innerHTML = ""; return; }
    const buckets = Object.entries(d.buckets || {});
    const media = Object.entries(state.machines?.hub?.media_bytes || {});
    el.innerHTML = `
      <div class="pf-top">
        <div class="pf-avatar">${esc(initials(d.device))}</div>
        <div class="pf-name">${esc(d.device)}</div>
        <div class="pf-sub">${d.events_total} events · ${presenceWord(d.last_seen_age_s)}</div>
      </div>
      <div class="pf-rows">
        <div class="pf-row"><span class="k">Last seen</span><span class="v">${d.last_seen_age_s == null ? "never" : fmtAge(d.last_seen_age_s)}<small>${esc(d.last_seen || "")}</small></span></div>
        <div class="pf-row"><span class="k">Active today</span><span class="v">${fmtDur(d.active_today_s)}</span></div>
        <div class="pf-row"><span class="k">Events today</span><span class="v">${d.events_today}</span></div>
        <div class="pf-row"><span class="k">Foreground</span><span class="v">${esc(d.foreground?.app || "—")}</span></div>
      </div>
      <div class="pf-section">Buckets</div>
      <div class="pf-rows" style="padding-top:0">
        ${buckets.map(([k, v]) => `<div class="pf-row"><span class="k">${esc(k)}</span><span class="v">${v}</span></div>`).join("") || '<div class="empty">none</div>'}
      </div>
      ${media.length ? `
      <div class="pf-section">Hub media storage</div>
      <div class="pf-rows" style="padding-top:0">
        ${media.map(([k, b]) => `<div class="pf-row"><span class="k">${esc(k)}</span><span class="v">${fmtBytes(b)}</span></div>`).join("")}
      </div>` : ""}`;
  }

  // -------------------------------------------------------- calendar view

  const DAY_START_MIN = 7 * 60;   // grid shows 07:00 – 21:00
  const DAY_MINUTES = 14 * 60;
  const PX_PER_MIN = 1;           // 60 px per hour, like Teams

  function renderCalendarView() {
    renderMiniMonth();
    renderWeekGrid();
  }

  function renderMiniMonth() {
    const el = $("#mini-month");
    const anchor = state.monthAnchor;
    const first = new Date(anchor.getFullYear(), anchor.getMonth(), 1);
    const gridStart = startOfWeek(first);
    const byDate = new Map();
    for (const day of state.monthCal?.days || []) byDate.set(day.date, day);

    const year = anchor.getFullYear();
    const title = anchor.toLocaleString("en-GB", { month: "long", year: "numeric" });
    let html = `<div class="mini-head"><b>${esc(title)}</b></div><div class="mini-grid">`;
    for (const wd of ["M", "T", "W", "T", "F", "S", "S"]) html += `<span class="wd">${wd}</span>`;
    const todayIso = isoDate(new Date());
    for (let i = 0; i < 42; i++) {
      const d = addDays(gridStart, i);
      const iso = isoDate(d);
      const mut = d.getMonth() !== anchor.getMonth() ? " mut" : "";
      const today = iso === todayIso ? " today" : "";
      const dot = byDate.get(iso)?.active_s > 30 ? '<span class="dot"></span>' : "";
      html += `<span class="mini-day${mut}${today}">${d.getDate()}${dot}</span>`;
      if (d.getFullYear() !== year && i > 27) break; // keep <= 6 rows
    }
    el.innerHTML = html + "</div>";
    $("#cal-title").textContent = title;
  }

  function renderWeekGrid() {
    const el = $("#week-grid");
    if (!state.weekCal) { el.innerHTML = '<div class="empty">Loading…</div>'; return; }
    const days = state.weekCal.days || [];
    const byDate = new Map(days.map((d) => [d.date, d]));
    const todayIso = isoDate(new Date());
    const now = new Date();

    let header = '<div class="cal-grid"><div class="cg-head"></div>';
    let gutter = '<div class="cg-gutter">';
    let cols = "";
    const weekDays = [...Array(7)].map((_, i) => addDays(state.weekAnchor, i));

    for (let h = DAY_START_MIN / 60; h <= DAY_START_MIN / 60 + DAY_MINUTES / 60; h++) {
      gutter += `<div class="hr">${String(h % 24).padStart(2, "0")}:00</div>`;
    }
    gutter += "</div>";

    for (const d of weekDays) {
      const iso = isoDate(d);
      const we = d.getDay() === 0 || d.getDay() === 6 ? " we" : "";
      const today = iso === todayIso ? " today" : "";
      header += `<div class="cg-head${we}${today}"><div class="dh">${d.toLocaleString("en-GB", { weekday: "short" }).toUpperCase()}</div><div class="dn">${d.getDate()}</div></div>`;
      const day = byDate.get(iso);
      let blocks = '<div class="hlines"></div>';
      if (day) {
        for (const a of day.approved || []) blocks += approvedBlock(a);
        for (const iv of uncoveredIntervals(day)) blocks += uncoveredBlock(iv);
        for (const a of day.afk || []) blocks += afkBlock(a);
      }
      if (iso === todayIso) {
        const mins = now.getHours() * 60 + now.getMinutes();
        if (mins >= DAY_START_MIN && mins <= DAY_START_MIN + DAY_MINUTES) {
          blocks += `<div class="nowline" style="top:${mins - DAY_START_MIN}px"><span class="nowtag">${fmtClock(now.toISOString())}</span></div>`;
        }
      }
      cols += `<div class="cg-col${we}">${blocks}</div>`;
    }
    el.innerHTML = header + gutter + cols + "</div>";

    $("#cal-sub").textContent =
      `Mon ${weekDays[0].getDate()} – Sun ${weekDays[6].getDate()} ${weekDays[6].toLocaleString("en-GB", { month: "short" })} · week`;
    $("#cal-device").innerHTML = `device <b>${esc(state.weekCal?.device || "—")}</b>`;
  }

  // ----- processed rendering (issue #48). Approved timesheet activities =
  // coloured blocks (category colour, project label); active time not
  // covered by an approval = grey; AFK unchanged. Drafts never arrive from
  // the API, so they cannot render.

  const GRID_END = DAY_START_MIN + DAY_MINUTES; // grid bottom, 21:00

  function categoryClass(category) {
    const slug = String(category || "").toLowerCase()
      .replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
    return slug ? "cat-" + slug : "cat-none";
  }

  function minuteOfDay(rfc3339) {
    const t = new Date(rfc3339);
    if (isNaN(t)) return null;
    return t.getHours() * 60 + t.getMinutes() + t.getSeconds() / 60;
  }

  function approvedInterval(item) {
    const a = minuteOfDay(item.start), b = minuteOfDay(item.end);
    if (a == null || b == null || b <= a) return null;
    return [Math.max(a, DAY_START_MIN), Math.min(b, GRID_END)];
  }

  function sessionInterval(item) {
    const a = minuteOfDay(item.start);
    if (a == null) return null;
    return [Math.max(a, DAY_START_MIN),
            Math.min(a + (item.duration_s || 0) / 60, GRID_END)];
  }

  function mergeIntervals(list) {
    const sorted = list.filter(Boolean).sort((x, y) => x[0] - y[0]);
    const out = [];
    for (const iv of sorted) {
      const last = out[out.length - 1];
      if (last && iv[0] <= last[1]) last[1] = Math.max(last[1], iv[1]);
      else out.push([iv[0], iv[1]]);
    }
    return out;
  }

  function subtractIntervals(base, minus) {
    const out = [];
    for (const [a, b] of base) {
      let cur = a;
      for (const [m0, m1] of minus) {
        if (m1 <= cur || m0 >= b) continue;
        if (m0 > cur) out.push([cur, Math.min(m0, b)]);
        cur = Math.max(cur, m1);
        if (cur >= b) break;
      }
      if (cur < b) out.push([cur, b]);
    }
    return out;
  }

  // Active session time minus the approved coverage, merged into blocks.
  // With no approved rows yet (empty bucket), every session is grey.
  function uncoveredIntervals(day) {
    const covered = mergeIntervals((day.approved || []).map(approvedInterval));
    const active = mergeIntervals((day.sessions || []).map(sessionInterval));
    return subtractIntervals(active, covered);
  }

  // Shared grid placement: clips to the 07:00-21:00 window, keeps a
  // readable 18 px minimum (same convention the old session blocks used).
  // Returns {top, height} in px, or null when fully outside the grid.
  function placeBlock(startMin, endMin) {
    let top = startMin - DAY_START_MIN;
    let height = (endMin - startMin) * PX_PER_MIN;
    if (top < 0) { height += top; top = 0; }
    if (top >= DAY_MINUTES || height <= 0) return null;
    height = Math.min(height, DAY_MINUTES - top);
    if (height < 18) height = 18;
    return { top, height };
  }

  function approvedBlock(item) {
    const iv = approvedInterval(item);
    if (!iv) return "";
    const p = placeBlock(iv[0], iv[1]);
    if (!p) return "";
    const tip = `${item.project || "No project"} · ${item.category || "Unclassified"}` +
      ` · ${fmtClock(item.start)}–${fmtClock(item.end)} · confidence ${Math.round((item.confidence || 0) * 100)}%`;
    return `<div class="ev ${categoryClass(item.category)}" style="top:${p.top}px;height:${p.height}px" title="${esc(tip)}">` +
      `<b>${esc(item.project || "—")}</b>` +
      `${p.height >= 30 ? `<span class="t">${fmtClock(item.start)} · ${esc(shortText(item.task))}</span>` : ""}</div>`;
  }

  function uncoveredBlock(iv) {
    const p = placeBlock(iv[0], iv[1]);
    if (!p) return "";
    return `<div class="ev uncovered" style="top:${p.top}px;height:${p.height}px" ` +
      `title="Unclassified active time · ${fmtDur((iv[1] - iv[0]) * 60)}"></div>`;
  }

  function afkBlock(item) {
    const a = minuteOfDay(item.start);
    if (a == null) return "";
    const p = placeBlock(a, a + Math.max(2, (item.duration_s || 0) / 60));
    if (!p) return "";
    return `<div class="ev afk" style="top:${p.top}px;height:${p.height}px"><b>AFK</b>` +
      `${p.height >= 30 ? `<span class="t">${fmtClock(item.start)} · ${fmtDur(item.duration_s)}</span>` : ""}</div>`;
  }

  function shortText(text) {
    return String(text || "").slice(0, 60);
  }

  // ------------------------------------------------------- timesheet view

  function tsMonthRange(d) {
    return [new Date(d.getFullYear(), d.getMonth(), 1),
            new Date(d.getFullYear(), d.getMonth() + 1, 0)];
  }

  function tsMonthLabel(d) {
    return d.toLocaleString("en-GB", { month: "long", year: "numeric" });
  }

  async function showTimesheet() {
    const monthInput = $("#ts-export-month");
    if (!monthInput.value) monthInput.value = isoMonth(new Date());
    $("#ts-export-btn").disabled = !/^\d{4}-\d{2}$/.test(monthInput.value);
    await refreshTsVocab();
    await Promise.all([refreshTsDays(), refreshTsDay(), refreshTsQuestions(), refreshTsStyle(), refreshTsActive(), refreshDayPlayer()]);
  }

  async function refreshTsVocab() {
    if (state.tsVocab) return;
    try {
      state.tsVocab = await fetchJSON("/api/timesheet/vocab");
    } catch (e) {
      state.tsVocab = { categories: [], projects: [] };
    }
    renderTsActive();
  }

  async function refreshTsDays() {
    const [from, to] = tsMonthRange(state.tsMonthAnchor);
    try {
      state.tsDays = await fetchJSON(`/api/timesheet/days?from=${isoDate(from)}&to=${isoDate(to)}`);
      renderTsDays();
    } catch (e) {
      showError(e.message);
    }
  }

  function renderTsDays() {
    const el = $("#ts-days");
    if (!state.tsDays) { el.innerHTML = '<div class="empty">Loading…</div>'; return; }
    $("#ts-month-label").textContent = tsMonthLabel(state.tsMonthAnchor);
    const days = state.tsDays.days || [];
    const [first, last] = tsMonthRange(state.tsMonthAnchor);
    const inMonth = (iso) => iso >= isoDate(first) && iso <= isoDate(last);
    let selectionChanged = false;
    if (!state.tsSelectedDay || !inMonth(state.tsSelectedDay)) {
      const todayIso = isoDate(new Date());
      state.tsSelectedDay = inMonth(todayIso) ? todayIso : (days.length ? days[0].day : isoDate(first));
      selectionChanged = true;
    }
    // First visit / month switch: the auto-selected day has no data yet.
    // (A day click re-renders too, but it fetches on its own.)
    if (selectionChanged) {
      refreshTsDay();
      refreshDayPlayer();
    }
    if (!days.length) {
      el.innerHTML = '<div class="empty">No drafted activities this month. Compile a day first (POST /api/timesheet/draft?date=…), or pick another month.</div>';
      return;
    }
    el.innerHTML = days.map((d) => `
      <button class="list-item ${d.day === state.tsSelectedDay ? "on" : ""}" data-day="${esc(d.day)}">
        <span class="li-body">
          <span class="li-name">${esc(d.day)}</span>
          <span class="day-counts">
            ${d.draft ? `<span class="dc">${d.draft} draft</span>` : ""}
            ${d.reviewed ? `<span class="dc reviewed">${d.reviewed} rev</span>` : ""}
            ${d.approved ? `<span class="dc approved">${d.approved} appr</span>` : ""}
          </span>
        </span>
      </button>`).join("");
    el.querySelectorAll(".list-item").forEach((btn) => {
      btn.addEventListener("click", () => selectTsDay(btn.dataset.day));
    });
  }

  async function refreshTsDay() {
    if (!state.tsSelectedDay) return;
    try {
      state.tsDraft = await fetchJSON(`/api/timesheet/draft?date=${state.tsSelectedDay}`);
      state.tsDirty.clear();
      renderTsRows();
      // Questions are day-scoped (issue #69): the panel always mirrors the
      // day list selection, so a new day means a new question set.
      refreshTsQuestions();
    } catch (e) {
      showError(e.message);
    }
  }

  function rowState(d) {
    return d.approved ? "approved" : d.reviewed ? "reviewed" : "draft";
  }

  function optionsWithCurrent(list, current) {
    const values = list.slice();
    if (current && !values.includes(current)) values.unshift(current);
    return values.map((v) =>
      `<option value="${esc(v)}"${v === current ? " selected" : ""}>${esc(v)}</option>`).join("");
  }

  // The project list the day-review dropdowns offer (issue #69): the
  // owner's ACTIVE PROJECTS shortlist by default, the full 189-entry
  // vocabulary behind the "all projects" escape hatch. The row's current
  // value is always offered (optionsWithCurrent prepends it) so an
  // inactive-coded draft stays editable.
  function tsProjectOptions() {
    const vocab = state.tsVocab || { projects: [], categories: [] };
    const active = state.tsActive?.active_projects || [];
    if (state.tsShowAllProjects || !active.length) return vocab.projects;
    return active;
  }

  function tsRowHtml(d) {
    const st = rowState(d);
    const sha = d.sources?.frame_sha16s?.[0];
    const frameUrl = sha
      ? `/api/timesheet/frame/${encodeURIComponent(sha)}?date=${state.tsSelectedDay}`
      : null;
    const conf = d.confidence || 0;
    const confCls = conf >= 0.8 ? "hi" : conf >= 0.6 ? "mid" : "low";
    const vocab = { projects: tsProjectOptions(), categories: state.tsVocab?.categories || [] };
    const lock = st === "approved" ? " disabled" : "";
    return `
      <div class="ts-row ${st}" data-id="${d.id}">
        <div class="ts-line1">
          <span class="ts-time">${fmtClock(d.start)}–${fmtClock(d.end)}</span>
          <span class="ts-dur">${fmtDur((new Date(d.end) - new Date(d.start)) / 1000)}</span>
          <span class="conf ${confCls}" title="analysis confidence">conf ${Math.round(conf * 100)}%</span>
          <span class="state ${st}">${st}</span>
          ${frameUrl
            ? `<a class="thumb" href="${frameUrl}" target="_blank" rel="noopener" title="evidence frame"><img src="${frameUrl}" alt="" loading="lazy" onerror="this.parentNode.style.display='none'"></a>`
            : '<span class="thumb" style="display:none"></span>'}
        </div>
        <div class="ts-grid">
          <select class="f-project" title="project"${lock}>${optionsWithCurrent(vocab.projects, d.project_guess)}</select>
          <select class="f-category" title="category"${lock}>${optionsWithCurrent(vocab.categories, d.category)}</select>
          <input class="f-task" title="task" placeholder="task" value="${esc(d.task || "")}"${lock}>
          <input class="f-comment" title="comment" placeholder="comment" value="${esc(d.comment || "")}"${lock}>
        </div>
        <div class="ts-actions">
          <button class="ts-btn ts-save" disabled${lock}>Save</button>
          ${st === "approved" ? "" : '<button class="ts-btn primary ts-approve">Approve</button>'}
        </div>
      </div>`;
  }

  function renderTsRows() {
    const el = $("#ts-rows");
    const title = $("#ts-day-title");
    const sub = $("#ts-day-sub");
    const approveAll = $("#ts-approve-all");
    if (!state.tsDraft) { el.innerHTML = '<div class="empty">Loading…</div>'; return; }
    // The payload lists superseded rows too (issue #60 state field); the
    // review page renders current rows only.
    const drafts = (state.tsDraft.drafts || []).filter((d) => d.state !== "superseded");
    const counts = { draft: 0, reviewed: 0, approved: 0 };
    for (const d of drafts) counts[rowState(d)]++;
    title.textContent = state.tsSelectedDay;
    sub.textContent = `${counts.draft} draft · ${counts.reviewed} reviewed · ${counts.approved} approved` +
      (state.tsDraft.status?.generated_at ? ` · compiled ${fmtClock(state.tsDraft.status.generated_at)}` : "");
    approveAll.disabled = !drafts.length || counts.approved === drafts.length;
    if (!drafts.length) {
      el.innerHTML = '<div class="empty">No draft activities for this day. POST /api/timesheet/draft?date=' +
        esc(state.tsSelectedDay) + ' compiles one from the captured data.</div>';
      return;
    }
    el.innerHTML = drafts.map(tsRowHtml).join("");
    el.querySelectorAll(".ts-row").forEach((row) => {
      const id = Number(row.dataset.id);
      const proj = row.querySelector(".f-project");
      const cat = row.querySelector(".f-category");
      const task = row.querySelector(".f-task");
      const comment = row.querySelector(".f-comment");
      const saveBtn = row.querySelector(".ts-save");
      const approveBtn = row.querySelector(".ts-approve");
      const markDirty = () => {
        state.tsDirty.set(id, {
          project_guess: proj.value,
          category: cat.value,
          task: task.value,
          comment: comment.value,
        });
        saveBtn.disabled = false;
      };
      [proj, cat, task, comment].forEach((c) => c.addEventListener("input", markDirty));
      saveBtn.addEventListener("click", () => saveRow(id));
      if (approveBtn) approveBtn.addEventListener("click", () => approveRow(id));
    });
  }

  async function saveRow(id) {
    const edit = state.tsDirty.get(id);
    if (!edit) return;
    try {
      await sendJSON(`/api/timesheet/draft/${id}`, "PUT", edit);
      state.tsDirty.delete(id);
      await Promise.all([refreshTsDay(), refreshTsDays()]);
    } catch (e) {
      showError(e.message);
    }
  }

  async function approveRow(id) {
    try {
      await sendJSON("/api/timesheet/approve", "POST", { date: state.tsSelectedDay, draft_id: id });
      await Promise.all([refreshTsDay(), refreshTsDays()]);
    } catch (e) {
      showError(e.message);
    }
  }

  async function approveAllDay() {
    try {
      await sendJSON("/api/timesheet/approve", "POST", { date: state.tsSelectedDay });
      await Promise.all([refreshTsDay(), refreshTsDays()]);
    } catch (e) {
      showError(e.message);
    }
  }

  function tsExport() {
    const month = $("#ts-export-month").value;
    if (/^\d{4}-\d{2}$/.test(month)) window.location.href = "/api/timesheet/export?month=" + month;
  }

  // Questions are day-scoped (issue #69): exactly the selected day, no
  // cross-day pile-up.
  async function refreshTsQuestions() {
    if (!state.tsSelectedDay) { renderTsQuestions(); return; }
    try {
      state.tsQuestions = await fetchJSON(
        `/api/timesheet/questions?status=open&date=${state.tsSelectedDay}`);
    } catch (e) {
      state.tsQuestions = null;
    }
    renderTsQuestions();
  }

  function questionHtml(q) {
    const ask = q.display_question || q.question;
    const langAttr = ask !== q.question ? ' lang="zh-Hant-HK"' : "";
    const conf = typeof q.auto_confidence === "number" ? q.auto_confidence : null;
    const lowConf = conf !== null && conf < 0.5;
    const evidence = (q.evidence || []).length > 0;
    const placeholder = lowConf && q.auto_detect
      ? `auto-detected: ${q.auto_detect}`
      : "your answer";
    const asked = fmtAge((Date.now() - new Date(q.created_at)) / 1000);
    const answerRow = `
        <div class="q-answer">
          <input placeholder="${esc(placeholder)}" aria-label="answer for question ${q.id}">
          <button class="ts-btn primary q-answer-btn">Answer</button>
          <button class="ts-btn q-skip-btn" title="Dismiss without answering — the owner is never forced">Skip</button>
        </div>`;
    if (!evidence) {
      // Evidence-less ask (issue #69): compact one-liner with an inline
      // answer box - no big card, no thumbnail hole. Low-confidence
      // auto-detects show muted with the guess only as the placeholder.
      const muted = lowConf ? " q-lowconf" : "";
      return `
      <div class="q-line${muted}" data-id="${q.id}">
        <div class="q-line-text"${langAttr} title="${esc(ask)}">${esc(ask)}</div>
        ${answerRow}
      </div>`;
    }
    const body = `
        <div class="q-text"${langAttr}>${esc(ask)}</div>
        <div class="q-meta">asked ${asked}</div>
        <div class="q-thumbs">${q.evidence.map((f) =>
          `<a href="${f.url}" target="_blank" rel="noopener" title="evidence frame"><img src="${f.url}" alt="" loading="lazy" onerror="this.parentNode.style.display='none'"></a>`).join("")}</div>
        ${answerRow}`;
    if (lowConf) {
      // Low-confidence auto-detect with evidence (issue #69): collapsed by
      // default, the guess in the summary; expand only on demand.
      const guess = q.auto_detect ? esc(q.auto_detect) : esc(ask);
      return `
      <details class="q-card q-collapsed" data-id="${q.id}">
        <summary><span class="q-guess"${q.auto_detect ? "" : langAttr}>${guess}</span><span class="q-conf">conf ${Math.round(conf * 100)}%</span></summary>
        ${body}
      </details>`;
    }
    return `
      <div class="q-card" data-id="${q.id}">${body}</div>`;
  }

  function renderTsQuestions() {
    const el = $("#ts-questions");
    if (!state.tsQuestions) { el.innerHTML = '<div class="hint">Open questions are not reachable right now.</div>'; return; }
    if (!state.tsSelectedDay) { el.innerHTML = '<div class="hint">Pick a day to see its open questions.</div>'; return; }
    const qs = state.tsQuestions?.questions || [];
    if (!qs.length) {
      el.innerHTML = `<div class="hint">No open questions for ${esc(state.tsSelectedDay)} — the analysis was confident, or nothing was captured.</div>`;
      return;
    }
    el.innerHTML = `<div class="q-day">${esc(state.tsSelectedDay)} · ${qs.length} open</div>` +
      qs.map(questionHtml).join("");
    el.querySelectorAll("[data-id]").forEach((card) => {
      const id = Number(card.dataset.id);
      const input = card.querySelector("input");
      const answerBtn = card.querySelector(".q-answer-btn");
      const skipBtn = card.querySelector(".q-skip-btn");
      const send = async () => {
        const text = input.value.trim();
        if (!text) return;
        answerBtn.disabled = true;
        try {
          await sendJSON(`/api/timesheet/questions/${id}/answer`, "POST", { answer: text });
          await refreshTsQuestions();
          dayPlayerQuestionChanged();
        } catch (e) {
          showError(e.message);
          answerBtn.disabled = false;
        }
      };
      answerBtn.addEventListener("click", send);
      input.addEventListener("keydown", (e) => { if (e.key === "Enter") send(); });
      skipBtn.addEventListener("click", async () => {
        skipBtn.disabled = true;
        try {
          await sendJSON(`/api/timesheet/questions/${id}/skip`, "POST", {});
          await refreshTsQuestions();
          dayPlayerQuestionChanged();
        } catch (e) {
          showError(e.message);
          skipBtn.disabled = false;
        }
      });
    });
  }

  async function refreshTsStyle() {
    try {
      state.tsStyle = await fetchJSON("/api/timesheet/style");
      state.tsStyleAvailable = true;
    } catch (e) {
      state.tsStyleAvailable = false;
    }
    renderTsStyle();
  }

  function renderTsStyle() {
    const el = $("#ts-style");
    if (state.tsStyleAvailable === false) {
      // Graceful degradation: the style backend (issue #53) is not on this
      // hub yet — the panel re-appears as soon as the endpoint exists.
      el.innerHTML = '<div class="hint">Style settings are not on this hub yet (GET /api/timesheet/style → 404). They land with the style-prompt backend; this panel picks them up automatically after the hub updates.</div>';
      return;
    }
    const s = state.tsStyle || { style_prompt: "", style_examples: [] };
    el.innerHTML = `
      <div class="ts-style">
        <label class="lbl-note" for="ts-style-prompt">Style prompt — how generated timesheet text is written (empty = built-in default)</label>
        <textarea id="ts-style-prompt" placeholder="e.g. concise professional English, verb-first">${esc(s.style_prompt || "")}</textarea>
        <div class="lbl-note">Few-shot examples (task / comment)</div>
        <div id="ts-style-examples"></div>
        <div class="ts-actions" style="justify-content:flex-start">
          <button class="ts-btn" id="ts-style-add">Add example</button>
          <button class="ts-btn primary" id="ts-style-save">Save style</button>
        </div>
        <div class="note" id="ts-style-note">Applies to the next day compile; frame analyses pick it up after the next hub restart.</div>
      </div>`;
    const exWrap = $("#ts-style-examples");
    const addExample = (ex) => {
      const row = document.createElement("div");
      row.className = "ts-ex";
      row.innerHTML = `
        <input class="ex-task" placeholder="task example" value="${esc(ex?.task || "")}">
        <input class="ex-comment" placeholder="comment example" value="${esc(ex?.comment || "")}">
        <button class="ts-ex-del" title="remove example">remove</button>`;
      row.querySelector(".ts-ex-del").addEventListener("click", () => row.remove());
      exWrap.appendChild(row);
    };
    (s.style_examples || []).forEach(addExample);
    $("#ts-style-add").addEventListener("click", () => addExample({}));
    $("#ts-style-save").addEventListener("click", async () => {
      // The raw prompt as the owner wrote it — the backend resolves empty
      // to the built-in default and validates on its side (issue #53).
      const payload = {
        style_prompt: $("#ts-style-prompt").value,
        style_examples: [...exWrap.querySelectorAll(".ts-ex")].map((row) => ({
          task: row.querySelector(".ex-task").value,
          comment: row.querySelector(".ex-comment").value,
        })),
      };
      try {
        // sync to the disk-verified value the PUT returns
        state.tsStyle = await sendJSON("/api/timesheet/style", "PUT", payload);
        $("#ts-style-note").textContent = "Saved. Applies to the next day compile; frame analyses pick it up after the next hub restart.";
      } catch (e) {
        showError(e.message);
      }
    });
  }

  // --------------------------- active projects (issue #69)

  async function refreshTsActive() {
    try {
      state.tsActive = await fetchJSON("/api/timesheet/active-projects");
      state.tsActiveAvailable = true;
    } catch (e) {
      state.tsActiveAvailable = false;
    }
    renderTsActive();
  }

  function renderTsActive() {
    const el = $("#ts-active");
    if (state.tsActiveAvailable === false) {
      // Graceful degradation, same contract as the style panel (issue #53):
      // the endpoint is not on this hub yet.
      el.innerHTML = '<div class="hint">The active-projects panel is not on this hub yet (GET /api/timesheet/active-projects → 404). It appears after the hub updates.</div>';
      return;
    }
    if (!state.tsVocab) { el.innerHTML = '<div class="hint">Loading vocabulary…</div>'; return; }
    const saved = state.tsActive?.active_projects || [];
    // Unsaved checkmarks live in tsActivePending so a filter re-render
    // never wipes them; null = nothing touched yet, mirror the saved set.
    const active = state.tsActivePending || new Set(saved);
    state.tsActivePending = new Set(active);
    const search = state.tsActiveSearch.toLowerCase();
    const projects = (state.tsVocab.projects || [])
      .filter((p) => !search || p.toLowerCase().includes(search));
    const rows = projects.map((p) => {
      const on = active.has(p);
      return `
        <label class="ap-row${on ? " on" : ""}" title="${esc(p)}">
          <input type="checkbox" class="ap-check" value="${esc(p)}"${on ? " checked" : ""}>
          <span class="ap-name">${esc(p)}</span>
        </label>`;
    }).join("");
    el.innerHTML = `
      <div class="ap-panel">
        <input id="ap-search" class="ap-search" placeholder="Filter ${esc(String((state.tsVocab.projects || []).length))} projects…" value="${esc(state.tsActiveSearch)}" autocomplete="off">
        <div class="ap-list">${rows || '<div class="hint">No project matches the filter.</div>'}</div>
        <div class="ap-foot">
          <span class="hint" id="ap-count">${active.size} active${active.size ? " · capped at 25" : " · empty = full vocabulary"}</span>
          <button class="ts-btn primary" id="ap-save">Save</button>
        </div>
      </div>`;
    el.querySelectorAll(".ap-check").forEach((box) => {
      box.addEventListener("change", () => {
        if (box.checked) state.tsActivePending.add(box.value);
        else state.tsActivePending.delete(box.value);
        const row = box.closest(".ap-row");
        if (row) row.classList.toggle("on", box.checked);
        $("#ap-count").textContent =
          `${state.tsActivePending.size} active${state.tsActivePending.size ? " · capped at 25" : " · empty = full vocabulary"}`;
      });
    });
    $("#ap-search").addEventListener("input", (e) => {
      state.tsActiveSearch = e.target.value;
      // keep the search text, re-render the filtered rows
      const value = e.target.value;
      renderTsActive();
      const box = $("#ap-search");
      box.focus();
      box.setSelectionRange(value.length, value.length);
    });
    $("#ap-save").addEventListener("click", async () => {
      const picked = [...state.tsActivePending];
      const saveBtn = $("#ap-save");
      saveBtn.disabled = true;
      try {
        state.tsActive = await sendJSON("/api/timesheet/active-projects", "PUT", {
          active_projects: picked,
        });
        state.tsActivePending = null;
        renderTsActive();
        // the day-review dropdowns default to the new shortlist immediately
        renderTsRows();
      } catch (e) {
        showError(e.message);
        saveBtn.disabled = false;
      }
    });
  }

  // ------------------------------------------------------ day player (#107)

  const DP = {
    SLOT_S: 30,
    SLOTS: 2880,
    START_S: 4 * 3600,
    DAY_S: 86400,
    NEAR_S: 45,
    BASE_SLOTS_PER_S: 32,
    AHEAD: 20,
    BEHIND: 4,
    MAX_LOADING: 6,
    HOLE_SLOTS: 4,
    PAD: 5,
    MARKER_GAP: 28,
    STEM: 14,
    TOP_APPS: 6,
    INTERACTIVE: "input, textarea, select, button, a[href], summary, [contenteditable]:not([contenteditable='false'])",
  };
  const DP_CHECK = '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M3.5 8.5l3 3 6-7" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/></svg>';
  const DP_QMARK = '<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M5.6 6.1c.1-1.6 1.3-2.7 2.9-2.7 1.7 0 2.9 1.1 2.9 2.6 0 1.3-.7 1.9-1.7 2.6-.9.6-1.2 1.1-1.2 2v.2" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/><circle cx="8.5" cy="13.3" r="1.15" fill="currentColor"/></svg>';
  const DP_IDS = {
    root: "day-player", date: "dp-date", prevDay: "dp-prev", nextDay: "dp-next", device: "dp-device", screen: "dp-screen",
    enlarge: "dp-enlarge", lb: "dp-lightbox", lbImg: "dp-lb-img", lbStage: "dp-lb-stage",
    lbClose: "dp-lb-close", lbIn: "dp-lb-zoom-in", lbOut: "dp-lb-zoom-out", lbReset: "dp-lb-zoom-reset",
    statActive: "dp-stat-active", statMeet: "dp-stat-meet", statQ: "dp-stat-q",
    meta: "dp-meta", wellbar: "dp-wellbar", clock: "dp-clock", nextday: "dp-nextday", frame: "dp-frame", host: "dp-host",
    pane: "dp-pane", spinner: "dp-spinner", transport: "dp-transport",
    first: "dp-first", play: "dp-play", playLabel: "dp-play-label", iconPlay: "dp-icon-play",
    iconPause: "dp-icon-pause", last: "dp-last", time: "dp-time", timeNextday: "dp-time-nextday",
    tl: "dp-tl", night: "dp-night", ruler: "dp-ruler", laneMeet: "dp-lane-meet", laneAfk: "dp-lane-afk",
    laneApps: "dp-lane-apps", gaps: "dp-gaps", playhead: "dp-playhead", scrub: "dp-scrub", pins: "dp-pins",
    legend: "dp-legend", tip: "dp-tip", status: "dp-status", card: "ts-qcard",
  };

  const dp = {
    day: null, model: null, phase: "loading", req: 0, loadError: null,
    device: getPref("dp-device") || null, devices: [],
    monitor: getPref("dp-monitor") || null, monitors: [],
    zoom: { scale: 1, tx: 0, ty: 0, drag: null },
    slot: 0, playing: false, speed: 1, selected: null, saving: false,
    cache: new Map(), queue: [], loadingCount: 0, shown: -1, shownImg: null, hasImage: false, hole: 0, metaKey: null,
    evidenceFor: null, evidenceCache: new Map(),
    staleTimer: 0, raf: 0, lastTs: 0, acc: 0, preloadTimer: 0, hideTimer: 0,
    drafts: new Map(), pins: new Map(), el: null,
  };

  function dpEls() {
    if (dp.el) return dp.el;
    const els = {};
    for (const [key, id] of Object.entries(DP_IDS)) els[key] = document.getElementById(id);
    els.speedButtons = [...document.querySelectorAll(".dp-seg")];
    dp.el = els;
    return els;
  }

  function dpNode(tag, cls, text) {
    const node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined) node.textContent = text;
    return node;
  }

  function dpMark(cls, icon) {
    const mark = dpNode("span", cls);
    mark.setAttribute("aria-hidden", "true");
    if (icon) mark.innerHTML = icon;
    return mark;
  }

  const dpPad2 = (n) => String(n).padStart(2, "0");
  const dpClampSlot = (slot) => Math.min(DP.SLOTS - 1, Math.max(0, slot));
  const dpPos = (frac) => `calc(${DP.PAD}px + (100% - ${2 * DP.PAD}px) * ${frac})`;
  const dpWidth = (frac) => `calc((100% - ${2 * DP.PAD}px) * ${frac})`;

  function stampParts(ts) {
    const m = /^(\d{4}-\d\d-\d\d)T(\d\d):(\d\d):(\d\d)/.exec(String(ts ?? ""));
    return m ? { date: m[1], sec: +m[2] * 3600 + +m[3] * 60 + +m[4] } : null;
  }

  function shiftIsoDate(day, n) {
    const [y, m, d] = day.split("-").map(Number);
    const x = new Date(Date.UTC(y, m - 1, d + n));
    return x.getUTCFullYear() + "-" + dpPad2(x.getUTCMonth() + 1) + "-" + dpPad2(x.getUTCDate());
  }

  function dpClock(off, withSec) {
    const t = ((DP.START_S + Math.round(off)) % DP.DAY_S + DP.DAY_S) % DP.DAY_S;
    const clock = dpPad2(Math.floor(t / 3600)) + ":" + dpPad2(Math.floor(t / 60) % 60);
    return withSec ? clock + ":" + dpPad2(t % 60) : clock;
  }

  const dpIsNext = (off) => off >= DP.DAY_S - DP.START_S;
  const dpDayPrefix = (off) => (dpIsNext(off) ? "Next day " : "");
  const dpClockLabel = (off) => dpDayPrefix(off) + dpClock(off, true);

  function buildDayModel(payload) {
    const day = payload.day || state.tsSelectedDay;
    const nextDay = shiftIsoDate(day, 1);
    const offsetOf = (ts) => {
      const p = stampParts(ts);
      if (!p) return null;
      if (p.date === day) return p.sec - DP.START_S;
      if (p.date === nextDay) return p.sec + DP.DAY_S - DP.START_S;
      return null;
    };
    const clipSpans = (list) => {
      const spans = [], ticks = [];
      for (const s of list || []) {
        const a = offsetOf(s.start), b = offsetOf(s.end);
        if (a == null || b == null) continue;
        const from = Math.max(0, a), to = Math.min(DP.DAY_S, b);
        if (to > from) spans.push([from, to]);
        else if (a >= 0 && a <= DP.DAY_S) ticks.push(a);
      }
      return { spans: mergeIntervals(spans), ticks };
    };
    const meeting = clipSpans(payload.meetings);
    const afk = clipSpans(payload.afk).spans;
    const windows = [];
    const perApp = new Map();
    for (const w of payload.windows || []) {
      const a = offsetOf(w.start), b = offsetOf(w.end);
      if (a == null || b == null) continue;
      const from = Math.max(0, a), to = Math.min(DP.DAY_S, b);
      if (to <= from) continue;
      const app = w.app || "(no app name)";
      windows.push({ from, to, app });
      if (!perApp.has(app)) perApp.set(app, []);
      perApp.get(app).push([from, to]);
    }
    windows.sort((x, y) => x.from - y.from || x.to - y.to);
    const minutesMinusAfk = (list) =>
      subtractIntervals(mergeIntervals(list), afk).reduce((sum, [a, b]) => sum + b - a, 0);
    const apps = [...perApp]
      .map(([app, list]) => ({ app, sec: minutesMinusAfk(list) }))
      .sort((x, y) => y.sec - x.sec || x.app.localeCompare(y.app));
    const appCode = new Map();
    const other = { count: 0, sec: 0 };
    apps.forEach((a, i) => {
      if (i < DP.TOP_APPS) {
        a.code = "dp-a" + (i + 1);
        appCode.set(a.app, a.code);
      } else {
        other.count += 1;
        other.sec += a.sec;
      }
    });
    const frames = [];
    for (const f of payload.frames || []) {
      const at = offsetOf(f.ts);
      if (at != null && at >= 0 && at < DP.DAY_S) frames.push({ at, url: f.url });
    }
    frames.sort((a, b) => a.at - b.at);
    const slotFrame = new Int32Array(DP.SLOTS).fill(-1);
    let near = 0;
    for (let s = 0; s < DP.SLOTS; s++) {
      const t = s * DP.SLOT_S;
      while (near + 1 < frames.length && Math.abs(frames[near + 1].at - t) < Math.abs(frames[near].at - t)) near++;
      if (frames.length && Math.abs(frames[near].at - t) <= DP.NEAR_S) slotFrame[s] = near;
    }
    const firstSlot = frames.length ? Math.floor(frames[0].at / DP.SLOT_S) : -1;
    const lastSlot = frames.length ? Math.floor(frames[frames.length - 1].at / DP.SLOT_S) : -1;
    const questions = [];
    let untimed = 0;
    for (const q of payload.questions || []) {
      if (q.status !== "open" && q.status !== "answered") continue;
      const at = q.ts == null ? null : offsetOf(q.ts);
      if (at == null) { untimed++; continue; }
      questions.push({
        id: q.id,
        at,
        slot: dpClampSlot(Math.round(at / DP.SLOT_S)),
        pinAt: Math.min(DP.DAY_S, Math.max(0, at)),
        outside: at < 0 || at >= DP.DAY_S,
        stamp: String(q.ts).replace("T", " ").slice(0, 19),
        status: q.status,
        answer: q.answer || "",
        question: String(q.question || ""),
        display: String(q.display_question || q.question || ""),
      });
    }
    questions.sort((x, y) => x.at - y.at || x.id - y.id);
    const activeS = minutesMinusAfk(windows.map((w) => [w.from, w.to]));
    const meetS = meeting.spans.reduce((sum, [a, b]) => sum + b - a, 0);
    return {
      day, frames, slotFrame, firstSlot, lastSlot, questions, untimed,
      meetings: meeting.spans, meetingTicks: meeting.ticks, afk, windows, apps, appCode, other,
      activeS, meetS,
      empty: !frames.length && !windows.length && !meeting.spans.length && !meeting.ticks.length && !afk.length && !questions.length,
    };
  }

  function dpSpanAt(list, t) {
    let lo = 0, hi = list.length - 1, hit = -1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      if (list[mid].from <= t) { hit = mid; lo = mid + 1; } else hi = mid - 1;
    }
    for (let i = hit; i >= 0 && i > hit - 8; i--) if (list[i].to > t) return list[i];
    return null;
  }

  function dpStateAt(off) {
    const m = dp.model;
    const inside = (list) => list.some(([a, b]) => off >= a && off < b);
    return {
      app: dpSpanAt(m.windows, off)?.app || null,
      meeting: inside(m.meetings),
      afk: inside(m.afk),
    };
  }

  function dpNearestFrame(t) {
    const frames = dp.model.frames;
    let lo = 0, hi = frames.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (frames[mid].at < t) lo = mid + 1; else hi = mid;
    }
    if (lo > 0 && Math.abs(frames[lo - 1].at - t) < Math.abs(frames[lo].at - t)) lo -= 1;
    return lo;
  }

  function dpLoadFrame(i) {
    let entry = dp.cache.get(i);
    if (entry) return entry;
    const frame = dp.model.frames[i];
    const img = new Image();
    entry = { img, ok: false, error: false, started: false };
    dp.cache.set(i, entry);
    img.alt = "Screen capture at " + dpClockLabel(frame.at);
    img.onload = () => { entry.ok = true; dpFrameDone(i, entry); };
    img.onerror = () => { entry.error = true; dpFrameDone(i, entry); };
    dp.queue.push(i);
    dpPump();
    return entry;
  }

  function dpFrameDone(i, entry) {
    dp.loadingCount = Math.max(0, dp.loadingCount - 1);
    dpPump();
    if (dp.cache.get(i) === entry && dp.phase === "ready" && !dp.playing && dp.model.slotFrame[dp.slot] === i) dpPaint();
  }

  function dpPump() {
    while (dp.loadingCount < DP.MAX_LOADING && dp.queue.length) {
      const i = dp.queue.shift();
      const entry = dp.cache.get(i);
      if (!entry || entry.started || entry.ok || entry.error) continue;
      entry.started = true;
      dp.loadingCount += 1;
      entry.img.src = dp.model.frames[i].url;
    }
  }

  function dpPreload() {
    const m = dp.model;
    if (!m || dp.phase !== "ready" || !m.frames.length) return;
    const current = m.slotFrame[dp.slot];
    const base = current >= 0 ? current : dpNearestFrame(dp.slot * DP.SLOT_S);
    const stride = dp.playing ? (dp.speed >= 4 ? 4 : dp.speed >= 2 ? 2 : 1) : 1;
    const wanted = [];
    if (current >= 0) wanted.push(current);
    for (let k = stride; k <= DP.AHEAD; k += stride) wanted.push(base + k);
    for (let k = 1; k <= DP.BEHIND; k++) wanted.push(base - k);
    const keep = new Set(wanted.filter((i) => i >= 0 && i < m.frames.length));
    if (dp.shown >= 0) keep.add(dp.shown);
    for (const i of keep) dpLoadFrame(i);
    for (const i of [...dp.cache.keys()]) if (!keep.has(i)) dp.cache.delete(i);
    dp.queue = wanted.filter((i) => {
      const entry = dp.cache.get(i);
      return entry && !entry.started;
    });
    dpPump();
  }

  function dpSchedulePreload() {
    if (dp.preloadTimer) return;
    dp.preloadTimer = setTimeout(() => {
      dp.preloadTimer = 0;
      dpPreload();
    }, 30);
  }

  // In-player zoom (#118): wheel on the picture zooms the playing frame
  // in place, drag pans, double-click resets - the zoom survives frame
  // changes so a chosen region can be watched across the day.
  function dpZoomTransform() {
    const e = dpEls();
    e.host.style.transform = `translate(${dp.zoom.tx}px, ${dp.zoom.ty}px) scale(${dp.zoom.scale})`;
    e.host.style.cursor = dp.zoom.scale > 1 ? (dp.zoom.drag ? "grabbing" : "grab") : "zoom-in";
  }

  function dpZoomReset() {
    dp.zoom.scale = 1;
    dp.zoom.tx = 0;
    dp.zoom.ty = 0;
    dpZoomTransform();
  }

  function dpZoomApply(factor) {
    if (!dp.hasImage) return;
    dp.zoom.scale = Math.min(8, Math.max(1, dp.zoom.scale * factor));
    if (dp.zoom.scale === 1) {
      dp.zoom.tx = 0;
      dp.zoom.ty = 0;
    }
    dpZoomTransform();
  }

  function dpZoomWire() {
    const e = dpEls();
    e.frame.addEventListener("wheel", (ev) => {
      if (!dp.hasImage) return;
      ev.preventDefault();
      dpZoomApply(ev.deltaY < 0 ? 1.15 : 0.87);
    }, { passive: false });
    e.host.addEventListener("pointerdown", (ev) => {
      if (dp.zoom.scale <= 1) return;
      dp.zoom.drag = { x: ev.clientX, y: ev.clientY, tx: dp.zoom.tx, ty: dp.zoom.ty };
      dpZoomTransform();
      ev.preventDefault();
    });
    window.addEventListener("pointermove", (ev) => {
      if (!dp.zoom.drag) return;
      dp.zoom.tx = dp.zoom.drag.tx + (ev.clientX - dp.zoom.drag.x);
      dp.zoom.ty = dp.zoom.drag.ty + (ev.clientY - dp.zoom.drag.y);
      dpZoomTransform();
    });
    window.addEventListener("pointerup", () => {
      if (!dp.zoom.drag) return;
      dp.zoom.drag = null;
      dpZoomTransform();
    });
    e.host.addEventListener("dblclick", dpZoomReset);
  }

  function dpShowImage(img) {
    const e = dpEls();
    clearTimeout(dp.staleTimer);
    e.frame.classList.remove("is-stale");
    e.spinner.hidden = true;
    if (dp.shownImg !== img) {
      e.host.replaceChildren(img);
      dp.shownImg = img;
    }
    dp.hasImage = true;
    dpZoomTransform();
    if (!e.pane.hidden) dpPane(null);
  }

  function dpShow(i, entry) {
    dpShowImage(entry.img);
    dp.shown = i;
  }

  function dpClearFrame() {
    const e = dpEls();
    clearTimeout(dp.staleTimer);
    e.frame.classList.remove("is-stale");
    e.spinner.hidden = true;
    e.host.replaceChildren();
    dp.shown = -1;
    dp.shownImg = null;
    dp.hasImage = false;
  }

  function dpEvidenceQuestion() {
    return dp.evidenceFor === null ? null : dp.model.questions.find((q) => q.id === dp.evidenceFor) || null;
  }

  function dpPaintEvidence(q) {
    const e = dpEls();
    let entry = dp.evidenceCache.get(q.id);
    if (!entry) {
      const img = new Image();
      entry = { img, ok: false, error: false };
      dp.evidenceCache.set(q.id, entry);
      img.alt = "Evidence frame at " + dpClockLabel(q.at);
      img.onload = () => { entry.ok = true; if (dp.evidenceFor === q.id) dpPaintEvidence(q); };
      img.onerror = () => { entry.error = true; if (dp.evidenceFor === q.id) dpPaintEvidence(q); };
      img.src = `/api/timesheet/questions/${q.id}/evidence/0`;
    }
    if (entry.ok) { dpShowImage(entry.img); return; }
    if (entry.error) {
      dp.evidenceFor = null;
      dpRenderCursor();
      return;
    }
    clearTimeout(dp.staleTimer);
    dp.staleTimer = setTimeout(() => {
      if (dp.hasImage) { e.frame.classList.add("is-stale"); e.spinner.hidden = false; }
      else dpPane("frame-loading");
    }, 160);
  }

  function dpPaint() {
    if (dp.phase !== "ready") return;
    const e = dpEls(), m = dp.model;
    const evidence = dpEvidenceQuestion();
    if (evidence) { dpPaintEvidence(evidence); return; }
    const i = m.slotFrame[dp.slot];
    if (i < 0) {
      dp.hole += 1;
      if (dp.playing && dp.hole <= DP.HOLE_SLOTS && dp.hasImage) return;
      dpClearFrame();
      dpPane(m.frames.length ? "noframe" : "noframes");
      return;
    }
    dp.hole = 0;
    const entry = dpLoadFrame(i);
    if (entry.ok) { dpShow(i, entry); return; }
    if (entry.error) {
      if (!dp.playing) { dpClearFrame(); dpPane("frame-error"); }
      return;
    }
    if (dp.playing) {
      for (let k = i - 1; k >= 0 && k >= i - 16; k--) {
        const back = dp.cache.get(k);
        if (back && back.ok) { dpShow(k, back); return; }
      }
      return;
    }
    clearTimeout(dp.staleTimer);
    dp.staleTimer = setTimeout(() => {
      if (dp.hasImage) { e.frame.classList.add("is-stale"); e.spinner.hidden = false; }
      else dpPane("frame-loading");
    }, 160);
  }

  function dpGapText() {
    const m = dp.model;
    const t = dp.slot * DP.SLOT_S;
    let next = 0;
    while (next < m.frames.length && m.frames[next].at < t) next++;
    const prev = next > 0 ? m.frames[next - 1] : null;
    const after = next < m.frames.length ? m.frames[next] : null;
    if (prev && after) return "No captures between " + dpClockLabel(prev.at) + " and " + dpClockLabel(after.at);
    if (after) return "No captures before " + dpClockLabel(after.at);
    if (prev) return "No captures after " + dpClockLabel(prev.at);
    return "";
  }

  function dpPane(variant, action) {
    const e = dpEls();
    if (!variant) { e.pane.replaceChildren(); e.pane.hidden = true; return; }
    const box = (icon, title, text, button) => {
      e.pane.replaceChildren();
      if (icon) {
        const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
        svg.setAttribute("aria-hidden", "true");
        svg.innerHTML = `<use href="${icon}"/>`;
        e.pane.append(svg);
      }
      e.pane.append(dpNode("span", "dp-big", title));
      if (text) e.pane.append(dpNode("span", "dp-small", text));
      if (button) {
        const btn = dpNode("button", "dp-wellbtn", button.label);
        btn.type = "button";
        btn.addEventListener("click", button.run);
        e.pane.append(btn);
      }
    };
    if (variant === "loading") {
      const skeleton = dpNode("div", "dp-skel");
      skeleton.append(dpNode("span"), dpNode("span"), dpNode("span"));
      e.pane.replaceChildren(skeleton);
    } else if (variant === "empty") {
      const who = dp.device ? " for " + dp.device : "";
      box("#i-cal", "Nothing recorded" + who + " on " + dp.day,
        "No screen captures, window activity or meetings were found for this machine between 04:00 and 04:00 the next day. Pick another day or machine above.");
    } else if (variant === "error") {
      box("#i-alert", "Couldn't load " + dp.day, dp.loadError === "http"
        ? "The hub answered with an error. Try again in a moment; if it keeps failing, the problem is on the hub side."
        : "The hub didn't answer. Check that it is running, then try again.",
        { label: "Try again", run: () => refreshDayPlayer() });
    } else if (variant === "noframe") {
      box("#i-noframe", "No frame", dpGapText());
    } else if (variant === "noframes") {
      box("#i-noframe", "No frames for this day",
        "Screen captures for this day are not on the hub. The timeline below still shows the recorded activity.");
    } else if (variant === "frame-error") {
      box("#i-noframe", "This frame couldn't be loaded",
        "The hub didn't return the capture. It may have been removed since the day was loaded.",
        { label: "Try again", run: () => { dp.cache.delete(dp.model.slotFrame[dp.slot]); dpPaint(); } });
    } else if (variant === "frame-loading") {
      box(null, "Loading frame…");
    }
    e.pane.hidden = false;
  }

  function dpRenderContext() {
    if (dp.selected === null || dp.phase !== "ready") return;
    document.querySelectorAll("#ts-qcard .dp-mini[data-step]").forEach((btn) => {
      const target = dp.slot + Number(btn.dataset.step);
      btn.disabled = target < 0 || target > DP.SLOTS - 1;
    });
  }

  function dpRenderCursor() {
    const e = dpEls(), m = dp.model;
    if (!m) return;
    const off = dp.slot * DP.SLOT_S;
    const next = dpIsNext(off);
    e.clock.textContent = dpClock(off);
    e.nextday.hidden = !next;
    e.timeNextday.hidden = !next;
    e.time.textContent = dpClock(off, true);
    e.scrub.value = String(dp.slot);
    e.tl.style.setProperty("--f", String(dp.slot / (DP.SLOTS - 1)));
    const st = dpStateAt(off);
    const parts = [];
    if (st.app) parts.push(st.app);
    if (st.meeting) parts.push("in a meeting");
    if (st.afk) parts.push("away");
    e.scrub.setAttribute("aria-valuetext",
      dpClockLabel(off) + (parts.length ? ", " + parts.join(", ") : "") + ", step " + (dp.slot + 1) + " of " + DP.SLOTS);
    const i = m.slotFrame[dp.slot];
    const evidence = dpEvidenceQuestion();
    const key = [evidence ? "e" + evidence.id : "", i, st.app, st.meeting, st.afk].join("|");
    if (key !== dp.metaKey) {
      dp.metaKey = key;
      const frag = document.createDocumentFragment();
      frag.append(dpNode("span", "dp-chip time", evidence
        ? "Evidence frame " + dpClockLabel(evidence.at)
        : (i >= 0 ? "Frame " + dpClockLabel(m.frames[i].at) : (m.frames.length ? "No frame" : "No frames"))));
      if (st.app) {
        const chip = dpNode("span", "dp-chip");
        chip.title = st.app;
        chip.append(dpMark("dp-sw " + (m.appCode.get(st.app) || "dp-ax")), document.createTextNode(st.app));
        frag.append(chip);
      }
      if (st.meeting) frag.append(dpNode("span", "dp-chip meet", "In meeting"));
      if (st.afk) frag.append(dpNode("span", "dp-chip afk", "Away"));
      e.meta.replaceChildren(frag);
    }
    dpPaint();
    dpRenderContext();
  }

  function dpSetSlot(slot, evidenceId) {
    dp.slot = dpClampSlot(slot);
    dp.evidenceFor = evidenceId || null;
    dpSchedulePreload();
    dpRenderCursor();
  }

  function dpSyncPlay() {
    const e = dpEls();
    e.playLabel.textContent = dp.playing ? "Pause" : "Play";
    e.play.setAttribute("aria-label", dp.playing ? "Pause" : "Play");
    e.iconPlay.hidden = dp.playing;
    e.iconPause.hidden = !dp.playing;
  }

  function dpSetPlaying(on, silent) {
    const m = dp.model;
    on = !!on && dp.phase === "ready" && !!m && m.firstSlot >= 0;
    if (on === dp.playing) return;
    dp.playing = on;
    dpSyncPlay();
    cancelAnimationFrame(dp.raf);
    if (on) {
      const restart = dp.slot >= m.lastSlot;
      dp.hole = 0;
      dp.acc = 0;
      dp.lastTs = 0;
      if (restart) {
        dp.slot = m.firstSlot;
        dp.evidenceFor = null;
      }
      dp.raf = requestAnimationFrame(dpTick);
      if (restart) dpRenderCursor();
      if (!silent) dpAnnounce("Playing at " + dp.speed + " times speed");
    } else {
      if (!silent) dpAnnounce("Paused at " + dpClockLabel(dp.slot * DP.SLOT_S));
      dpPaint();
    }
    dpSchedulePreload();
  }

  function dpTick(ts) {
    const m = dp.model;
    if (!m || dp.phase !== "ready") { dpSetPlaying(false, true); return; }
    if (dp.lastTs === 0) dp.lastTs = ts;
    dp.acc += Math.min(0.25, (ts - dp.lastTs) / 1000) * dp.speed * DP.BASE_SLOTS_PER_S;
    dp.lastTs = ts;
    const advance = Math.floor(dp.acc);
    if (advance > 0) {
      dp.acc -= advance;
      if (dp.slot + advance >= m.lastSlot) {
        dpSetSlot(m.lastSlot);
        dpSetPlaying(false, true);
        dpAnnounce("Reached the last frame of the day");
        return;
      }
      dpSetSlot(dp.slot + advance);
    }
    dp.raf = requestAnimationFrame(dpTick);
  }

  function dpToggle() {
    dpSetPlaying(!dp.playing);
  }

  function dpStep(delta) {
    dpSetPlaying(false);
    dpSetSlot(dp.slot + delta);
  }

  function dpAppRuns(m) {
    const runs = [];
    for (const w of m.windows) {
      const code = m.appCode.get(w.app) || "dp-ax";
      const last = runs[runs.length - 1];
      if (last && last.code === code && w.from <= last.to) last.to = Math.max(last.to, w.to);
      else runs.push({ code, from: w.from, to: w.to });
    }
    return runs;
  }

  function dpSeg(cls, from, to) {
    const node = dpNode("span", cls);
    node.style.left = (from / DP.DAY_S * 100).toFixed(4) + "%";
    node.style.width = ((to - from) / DP.DAY_S * 100).toFixed(4) + "%";
    return node;
  }

  function dpBuildRuler() {
    const e = dpEls(), m = dp.model;
    if (!m || dp.phase !== "ready") return;
    const usable = e.tl.clientWidth - 2 * DP.PAD;
    if (usable <= 0) return;
    const every = [1, 2, 3, 4, 6].find((k) => k * usable / 24 >= 38) || 6;
    const nextDate = shiftIsoDate(m.day, 1).slice(5);
    const frag = document.createDocumentFragment();
    const hours = [];
    for (let h = 0; h <= 24; h += every) {
      const edge = h === 0 ? " dp-edge-first" : h === 24 ? " dp-edge-last" : "";
      const label = dpNode("span", "dp-hour" + edge, dpPad2((4 + h) % 24));
      label.style.left = dpPos(h / 24);
      frag.append(label);
      hours.push(label);
    }
    const tag = dpNode("span", "dp-hour dp-midnight", usable < 520 ? nextDate : "Next day " + nextDate);
    tag.style.left = dpPos(1 - DP.START_S / DP.DAY_S);
    frag.append(tag);
    e.ruler.replaceChildren(frag);
    dpDeclutterRuler(hours, tag);
    const minGap = 104 / (usable / DP.DAY_S);
    const gaps = document.createDocumentFragment();
    let prevTo = 0;
    const mark = (to) => {
      if (to - prevTo < minGap) return;
      const label = dpNode("span", "dp-gaplabel");
      label.style.left = (prevTo / DP.DAY_S * 100).toFixed(4) + "%";
      label.style.width = ((to - prevTo) / DP.DAY_S * 100).toFixed(4) + "%";
      label.append(dpNode("span", "", "No activity"));
      gaps.append(label);
    };
    for (const run of dpAppRuns(m)) {
      mark(run.from);
      prevTo = Math.max(prevTo, run.to);
    }
    mark(DP.DAY_S);
    e.gaps.replaceChildren(gaps);
  }

  function dpDeclutterRuler(hours, tag) {
    const rect = (node) => node.getBoundingClientRect();
    const touches = (a, b) => a.left < b.right + 2 && a.right > b.left - 2;
    const kept = [hours[0], hours[hours.length - 1]].map(rect);
    tag.hidden = kept.some((k) => touches(rect(tag), k));
    if (!tag.hidden) kept.push(rect(tag));
    for (const label of hours.slice(1, -1)) label.hidden = kept.some((k) => touches(rect(label), k));
  }

  function dpRefreshPin(q) {
    const btn = dp.pins.get(q.id);
    if (!btn) return;
    const done = q.status === "answered";
    btn.classList.toggle("is-done", done);
    btn.classList.toggle("is-open", !done);
    btn.setAttribute("aria-expanded", String(dp.selected === q.id));
    btn.setAttribute("aria-label",
      (q.outside ? "" : dpDayPrefix(q.at)) + dpClock(q.at, true) + ", " + (done ? "answered" : "open") + " question");
    btn.firstChild.innerHTML = done ? DP_CHECK : DP_QMARK;
  }

  function dpBuildPins() {
    const e = dpEls(), m = dp.model;
    dp.pins.clear();
    const frag = document.createDocumentFragment();
    for (const q of m.questions) {
      const wrap = dpNode("div", "dp-pinwrap");
      wrap.dataset.frac = String(q.pinAt / DP.DAY_S);
      wrap.append(dpNode("span", "dp-stem"));
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "dp-pin";
      btn.setAttribute("aria-controls", e.card.id);
      btn.setAttribute("aria-describedby", e.tip.id);
      btn.append(dpMark("dp-marker"));
      wrap.append(btn);
      dp.pins.set(q.id, btn);
      frag.append(wrap);
      btn.addEventListener("pointerenter", (ev) => { if (ev.pointerType !== "touch") dpPinTip(q, btn); });
      btn.addEventListener("pointerleave", dpHideTipSoon);
      btn.addEventListener("focus", () => dpPinTip(q, btn));
      btn.addEventListener("blur", dpHideTipSoon);
      btn.addEventListener("click", () => dpOpenQuestion(q, true));
    }
    e.pins.replaceChildren(frag);
    m.questions.forEach(dpRefreshPin);
  }

  function dpLayoutPins() {
    const e = dpEls();
    const usable = e.pins.clientWidth - 2 * DP.PAD;
    const wraps = [...e.pins.children];
    if (usable <= 0 || !wraps.length) return;
    const targets = wraps.map((wrap) => DP.PAD + usable * Number(wrap.dataset.frac));
    const groups = [];
    targets.forEach((x, index) => {
      groups.push({ sum: x - index * DP.MARKER_GAP, count: 1, from: index, to: index });
      while (groups.length > 1) {
        const b = groups[groups.length - 1], a = groups[groups.length - 2];
        if (a.sum / a.count <= b.sum / b.count) break;
        groups.pop();
        groups.pop();
        groups.push({ sum: a.sum + b.sum, count: a.count + b.count, from: a.from, to: b.to });
      }
    });
    const placed = targets.slice();
    for (const g of groups) {
      const base = g.sum / g.count;
      for (let i = g.from; i <= g.to; i++) placed[i] = base + i * DP.MARKER_GAP;
    }
    const half = DP.MARKER_GAP / 2;
    const left = Math.min(...placed), right = Math.max(...placed);
    const shift = left < half ? half - left : right > e.pins.clientWidth - half ? e.pins.clientWidth - half - right : 0;
    wraps.forEach((wrap, index) => {
      const dx = placed[index] + shift - targets[index];
      wrap.style.left = targets[index].toFixed(1) + "px";
      wrap.lastChild.style.transform = `translateX(${dx.toFixed(1)}px)`;
      const stem = wrap.firstChild;
      stem.style.height = Math.hypot(dx, DP.STEM).toFixed(1) + "px";
      stem.style.transform = `translateX(-50%) rotate(${(Math.atan2(dx, DP.STEM) * 180 / Math.PI).toFixed(2)}deg)`;
    });
  }

  function dpRenderTimeline() {
    const e = dpEls(), m = dp.model;
    e.night.style.left = dpPos(1 - DP.START_S / DP.DAY_S);
    e.night.style.width = dpWidth(DP.START_S / DP.DAY_S);
    e.laneMeet.replaceChildren(
      ...m.meetings.map(([a, b]) => dpSeg("dp-span dp-meet", a, b)),
      ...m.meetingTicks.map((t) => dpSeg("dp-span dp-meet dp-tick", t - DP.SLOT_S, t + DP.SLOT_S)),
    );
    e.laneAfk.replaceChildren(...m.afk.map(([a, b]) => dpSeg("dp-span dp-afk", a, b)));
    e.laneApps.replaceChildren(...dpAppRuns(m).map((r) => dpSeg("dp-run " + r.code, r.from, r.to)));
    dpBuildPins();
    dpBuildRuler();
    dpLayoutPins();
  }

  function dpLegendItem(markCls, icon, name, minutes) {
    const item = document.createElement("li");
    item.append(dpMark(markCls, icon), dpNode("span", "dp-name", name));
    if (minutes) item.append(dpNode("span", "dp-min", minutes));
    return item;
  }

  function dpCountItem(icon, markerCls, n, word) {
    const span = dpNode("span", "dp-count");
    span.append(dpMark("dp-mk " + markerCls, icon), document.createTextNode(n + " " + word));
    return span;
  }

  function dpRenderLegend() {
    const e = dpEls(), m = dp.model;
    const frag = document.createDocumentFragment();
    for (const a of m.apps) {
      if (a.code) frag.append(dpLegendItem("dp-sw " + a.code, null, a.app, fmtDur(a.sec)));
    }
    if (m.other.count) {
      frag.append(dpLegendItem("dp-sw dp-ax", null, "Other apps (" + m.other.count + ")", fmtDur(m.other.sec)));
    }
    frag.append(dpLegendItem("dp-sw dp-sw-meet", null, "Meeting"));
    frag.append(dpLegendItem("dp-sw dp-sw-afk", null, "Away (AFK)"));
    frag.append(dpLegendItem("dp-mk is-open", DP_QMARK, "Open question"));
    frag.append(dpLegendItem("dp-mk is-done", DP_CHECK, "Answered"));
    if (m.untimed) {
      const one = m.untimed === 1;
      frag.append(dpNode("li", "dp-note", m.untimed + (one ? " question has" : " questions have")
        + " no time attached and " + (one ? "is" : "are") + " not on the timeline. Look for "
        + (one ? "it" : "them") + " under Open questions."));
    }
    e.legend.replaceChildren(frag);
  }

  function dpRenderStats() {
    const e = dpEls(), m = dp.model;
    if (!m) {
      for (const el of [e.statActive, e.statMeet, e.statQ]) el.textContent = "…";
      return;
    }
    const meetings = m.meetings.length;
    const open = m.questions.filter((q) => q.status !== "answered").length;
    e.statActive.textContent = m.activeS ? fmtDur(m.activeS) : "0 min";
    e.statMeet.textContent = m.meetS
      ? fmtDur(m.meetS) + (meetings ? " · " + meetings + (meetings === 1 ? " meeting" : " meetings") : "")
      : "0 min";
    e.statQ.replaceChildren(
      dpCountItem(DP_QMARK, "is-open", open, "open"),
      dpCountItem(DP_CHECK, "is-done", m.questions.length - open, "answered"),
    );
  }

  function dpSelectedQuestion() {
    return dp.model?.questions.find((q) => q.id === dp.selected) || null;
  }

  function dpSyncSubmit() {
    const q = dpSelectedQuestion();
    const submit = $("#dp-submit"), answer = $("#dp-answer");
    if (!q || !submit || !answer) return;
    const done = q.status === "answered";
    submit.disabled = dp.saving || (done && answer.value.trim() === q.answer.trim());
    submit.textContent = dp.saving ? "Saving…" : done ? "Update answer" : "Mark answered";
  }

  function dpCardMessages(noteText, alertText) {
    const note = $("#dp-note"), alertEl = $("#dp-alert");
    if (!note || !alertEl) return;
    note.textContent = noteText || "";
    alertEl.textContent = alertText || "";
    alertEl.hidden = !alertText;
  }

  function dpRenderCard() {
    const e = dpEls();
    const q = dpSelectedQuestion();
    if (!q) {
      e.card.hidden = true;
      e.card.replaceChildren();
      return;
    }
    const done = q.status === "answered";
    const translated = q.display !== q.question;
    e.card.hidden = false;
    e.card.innerHTML = `
      <article class="dp-qcard" tabindex="-1" aria-labelledby="dp-qtext">
        <div class="dp-qtop">
          <span class="dp-lozenge ${done ? "done" : "open"}">${done ? "Answered" : "Open"}</span>
          <span class="dp-qnum">Question #${esc(String(q.id))}</span>
          <button type="button" class="icon-btn sm" id="dp-qclose" title="Close (Esc)" aria-label="Close question"><svg><use href="#i-close"/></svg></button>
        </div>
        <p class="dp-qtext clamped" id="dp-qtext"${translated ? ' lang="zh-Hant-HK"' : ""}>${esc(q.display)}</p>
        <button type="button" class="dp-more" id="dp-more" hidden>Show full text</button>
        ${q.outside ? `<p class="dp-qnote">This question's evidence (${esc(q.stamp)}) is outside this day's 04:00 to 04:00 window, so only its own evidence frame can be shown here.</p>` : ""}
        ${translated ? `<details class="dp-orig"><summary>Show original text</summary><p lang="en">${esc(q.question)}</p></details>` : ""}
        <div class="dp-ctx" role="group" aria-labelledby="dp-ctx-label">
          <div class="dp-ctx-head">
            <span class="dp-k" id="dp-ctx-label">Context</span>
            <button type="button" class="dp-mini" id="dp-anchor" title="Back to this question's evidence frame" aria-label="Back to the evidence frame, ${dpClock(q.at, true)}"><svg aria-hidden="true"><use href="#i-anchor"/></svg><span>${dpClock(q.at, true)}</span></button>
          </div>
          <div class="dp-ctx-jumps">
            <button type="button" class="dp-mini" data-step="-10">&minus;5 min</button>
            <button type="button" class="dp-mini" data-step="-2">&minus;1 min</button>
            <button type="button" class="dp-mini" data-step="2">+1 min</button>
            <button type="button" class="dp-mini" data-step="10">+5 min</button>
          </div>
        </div>
        <label class="dp-lbl" for="dp-answer">Your answer</label>
        <textarea class="dp-answer" id="dp-answer" rows="3" placeholder="Describe what you were working on"></textarea>
        <div class="dp-qactions">
          <button type="button" class="ts-btn primary" id="dp-submit"></button>
          <span class="dp-note" id="dp-note" role="status"></span>
          <span class="dp-alert" id="dp-alert" role="alert" hidden></span>
        </div>
      </article>`;
    const text = $("#dp-qtext");
    const more = $("#dp-more");
    let expanded = false;
    const applyClamp = () => {
      const overflows = text.scrollHeight > text.clientHeight + 1;
      text.classList.toggle("clamped", !expanded);
      text.classList.toggle("expanded", expanded);
      more.hidden = !expanded && !overflows;
      more.textContent = expanded ? "Show less" : "Show full text";
    };
    more.addEventListener("click", () => { expanded = !expanded; applyClamp(); });
    applyClamp();
    $("#dp-qclose").addEventListener("click", () => dpCloseCard(true));
    e.card.querySelectorAll(".dp-mini[data-step]").forEach((btn) =>
      btn.addEventListener("click", () => dpStep(Number(btn.dataset.step))));
    $("#dp-anchor").addEventListener("click", () => {
      dpSetPlaying(false);
      dpSetSlot(q.slot, q.id);
    });
    const answer = $("#dp-answer");
    answer.value = dp.drafts.get(q.id) ?? q.answer;
    answer.addEventListener("input", () => {
      if (answer.value === q.answer) dp.drafts.delete(q.id); else dp.drafts.set(q.id, answer.value);
      dpCardMessages();
      dpSyncSubmit();
    });
    $("#dp-submit").addEventListener("click", dpSubmitAnswer);
    dpSyncSubmit();
    dpRenderContext();
  }

  function dpOpenQuestion(q, moveFocus) {
    dpSetPlaying(false);
    dp.selected = q.id;
    dpSetSlot(q.slot, q.id);
    dpHideTip();
    dpRenderCard();
    dp.model.questions.forEach(dpRefreshPin);
    if (moveFocus) $(".dp-qcard")?.focus();
  }

  function dpCloseCard(refocus) {
    const pin = dp.selected === null ? null : dp.pins.get(dp.selected);
    dp.selected = null;
    dpRenderCard();
    if (dp.model) dp.model.questions.forEach(dpRefreshPin);
    if (refocus && pin) pin.focus();
  }

  async function dpSubmitAnswer() {
    const q = dpSelectedQuestion();
    const answer = $("#dp-answer");
    if (!q || !answer || dp.saving) return;
    const text = answer.value.trim();
    if (!text) {
      dpCardMessages("", "Write an answer first. The hub doesn't save an empty one.");
      answer.focus();
      return;
    }
    dp.saving = true;
    dpSyncSubmit();
    dpCardMessages();
    let failure = null;
    try {
      const res = await fetch(`/api/timesheet/questions/${q.id}/answer`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ answer: text }),
      });
      if (!res.ok) throw new Error("HTTP " + res.status);
      const updated = await res.json();
      q.status = "answered";
      q.answer = updated?.answer ?? text;
      dp.drafts.delete(q.id);
    } catch (err) {
      failure = err;
    }
    dp.saving = false;
    if (failure) {
      dpCardMessages("", failure.message === "HTTP 404"
        ? "This question is no longer on the hub. A newer compile may have replaced it."
        : "The hub didn't save the answer. Your text is kept here, so you can try again.");
      dpSyncSubmit();
      return;
    }
    dpRenderCard();
    $("#dp-note").textContent = "Answer saved.";
    $("#dp-answer").focus();
    dpRefreshPin(q);
    dpRenderStats();
    refreshTsQuestions();
  }

  function dpAnnounce(text) {
    const el = dpEls().status;
    el.textContent = "";
    setTimeout(() => { el.textContent = text; }, 30);
  }

  function dpTipContent(title, status, body, foot) {
    const e = dpEls();
    const frag = document.createDocumentFragment();
    const head = dpNode("span", "dp-tip-head");
    head.append(dpNode("b", "", title));
    if (status) head.append(document.createTextNode(" · "), dpNode("span", "dp-tip-status " + status, status === "done" ? "Answered" : "Open"));
    frag.append(head, dpNode("span", "dp-tip-body", body));
    if (foot) frag.append(dpNode("span", "dp-tip-foot", foot));
    e.tip.replaceChildren(frag);
  }

  function dpTipShow(centerX, top, bottom) {
    const e = dpEls();
    clearTimeout(dp.hideTimer);
    e.tip.hidden = false;
    e.tip.style.left = "0px";
    const width = e.tip.getBoundingClientRect().width;
    const height = e.tip.getBoundingClientRect().height;
    const x = Math.min(Math.max(8, centerX - width / 2), window.innerWidth - width - 8);
    const above = top - height - 8;
    e.tip.style.left = Math.round(x) + "px";
    e.tip.style.top = Math.round(above >= 8 ? above : bottom + 8) + "px";
  }

  function dpHideTip() {
    clearTimeout(dp.hideTimer);
    dpEls().tip.hidden = true;
  }

  function dpHideTipSoon() {
    clearTimeout(dp.hideTimer);
    dp.hideTimer = setTimeout(() => {
      if (!dpEls().tip.matches(":hover")) dpEls().tip.hidden = true;
    }, 140);
  }

  function dpPinTip(q, btn) {
    const r = btn.getBoundingClientRect();
    dpTipContent((q.outside ? "" : dpDayPrefix(q.at)) + dpClock(q.at, true),
      q.status === "answered" ? "done" : "open", q.display,
      dp.selected === q.id ? "" : "Click or press Enter to open");
    dpTipShow(r.left + r.width / 2, r.top + 6, r.bottom);
  }

  function dpTrackTip(ev) {
    const e = dpEls(), m = dp.model;
    if (dp.phase !== "ready") return;
    const rect = e.tl.getBoundingClientRect();
    const ratio = Math.min(1, Math.max(0, (ev.clientX - rect.left - DP.PAD) / (rect.width - 2 * DP.PAD)));
    const slot = dpClampSlot(Math.round(ratio * (DP.SLOTS - 1)));
    const st = dpStateAt(slot * DP.SLOT_S);
    const parts = [];
    if (m.slotFrame[slot] < 0) parts.push("no frame");
    if (st.app) parts.push(st.app);
    if (st.meeting) parts.push("in a meeting");
    if (st.afk) parts.push("away");
    dpTipContent(dpClockLabel(slot * DP.SLOT_S), "", parts.join(" · ") || "no activity", "");
    dpTipShow(ev.clientX, rect.top, rect.bottom);
  }

  function dpSetPhase(phase) {
    const e = dpEls();
    dp.phase = phase;
    const ready = phase === "ready";
    const hasFrames = ready && dp.model.firstSlot >= 0;
    e.root.classList.toggle("is-loading", phase === "loading");
    e.root.setAttribute("aria-busy", String(phase === "loading"));
    e.transport.hidden = !ready && phase !== "loading";
    e.wellbar.hidden = !ready;
    e.play.disabled = !hasFrames;
    e.first.disabled = !hasFrames;
    e.last.disabled = !hasFrames;
    e.scrub.disabled = !ready;
    e.speedButtons.forEach((b) => { b.disabled = !hasFrames; });
    if (!ready) dpClearFrame();
    if (phase === "loading") dpPane("loading");
    else if (phase === "empty") dpPane("empty");
    else if (phase === "error") dpPane("error");
    else dpPane(null);
  }

  // Machine switcher (#116): offer the day's devices and remember the
  // effective one (the server picks the busiest when we don't ask).
  function dpApplyDeviceOptions(payload) {
    const e = dpEls();
    const list = Array.isArray(payload.devices) ? payload.devices : [];
    dp.devices = list.map((d) => d.device);
    dp.device = payload.device || null;
    setPref("dp-device", dp.device);
    if (e.device) {
      if (!list.length) {
        e.device.hidden = true;
        e.device.replaceChildren();
      } else {
        e.device.hidden = false;
        e.device.replaceChildren(
          ...list.map((d) => {
            const opt = document.createElement("option");
            opt.value = d.device;
            opt.textContent = `${d.device} · ${d.frames} frames`;
            opt.selected = d.device === dp.device;
            return opt;
          }),
        );
      }
    }
    // Screen picker (#118): the monitors of the effective device.
    const screens = Array.isArray(payload.monitors) ? payload.monitors : [];
    dp.monitors = screens.map((m) => m.monitor);
    dp.monitor = payload.monitor || null;
    setPref("dp-monitor", dp.monitor);
    if (e.screen) {
      if (screens.length < 2) {
        e.screen.hidden = true;
        e.screen.replaceChildren();
      } else {
        e.screen.hidden = false;
        e.screen.replaceChildren(
          ...screens.map((m) => {
            const opt = document.createElement("option");
            opt.value = m.monitor;
            opt.textContent = `${m.monitor} · ${m.frames} frames`;
            opt.selected = m.monitor === dp.monitor;
            return opt;
          }),
        );
      }
    }
  }

  // Frame lightbox (#118): full-size inspection of the shown capture.
  const dpLb = { open: false, scale: 1, tx: 0, ty: 0, drag: null, opener: null };

  function dpLbTransform() {
    const e = dpEls();
    e.lbImg.style.transform = `translate(${dpLb.tx}px, ${dpLb.ty}px) scale(${dpLb.scale})`;
    e.lbImg.style.cursor = dpLb.scale > 1 ? (dpLb.drag ? "grabbing" : "grab") : "default";
  }

  function dpLbReset() {
    dpLb.scale = 1;
    dpLb.tx = 0;
    dpLb.ty = 0;
    dpLbTransform();
  }

  function dpLbZoom(factor) {
    dpLb.scale = Math.min(8, Math.max(1, dpLb.scale * factor));
    if (dpLb.scale === 1) {
      dpLb.tx = 0;
      dpLb.ty = 0;
    }
    dpLbTransform();
  }

  function dpLbClose() {
    if (!dpLb.open) return;
    const e = dpEls();
    dpLb.open = false;
    e.lb.hidden = true;
    e.lbImg.src = "";
    document.removeEventListener("keydown", dpLbKeys);
    if (dpLb.opener && dpLb.opener.focus) dpLb.opener.focus();
    dpLb.opener = null;
  }

  function dpLbKeys(ev) {
    if (ev.key === "Escape") {
      ev.preventDefault();
      dpLbClose();
    } else if (ev.key === "+" || ev.key === "=") {
      ev.preventDefault();
      dpLbZoom(1.25);
    } else if (ev.key === "-") {
      ev.preventDefault();
      dpLbZoom(0.8);
    } else if (ev.key === "0") {
      ev.preventDefault();
      dpLbReset();
    }
  }

  function dpLbOpen() {
    if (dp.shown < 0 || !dp.model || !dp.model.frames[dp.shown]) return;
    const e = dpEls();
    dpLb.opener = document.activeElement;
    dpLb.open = true;
    e.lbImg.src = dp.model.frames[dp.shown].url;
    e.lb.hidden = false;
    dpLbReset();
    e.lbClose.focus();
    document.addEventListener("keydown", dpLbKeys);
  }

  function dpLbWire() {
    const e = dpEls();
    if (!e.lb) return;
    e.enlarge.addEventListener("click", dpLbOpen);
    e.lbClose.addEventListener("click", dpLbClose);
    e.lbIn.addEventListener("click", () => dpLbZoom(1.25));
    e.lbOut.addEventListener("click", () => dpLbZoom(0.8));
    e.lbReset.addEventListener("click", dpLbReset);
    e.lb.addEventListener("mousedown", (ev) => {
      if (ev.target === e.lb) dpLbClose();
    });
    e.lbStage.addEventListener("wheel", (ev) => {
      ev.preventDefault();
      dpLbZoom(ev.deltaY < 0 ? 1.15 : 0.87);
    }, { passive: false });
    e.lbImg.addEventListener("dblclick", dpLbReset);
    e.lbImg.addEventListener("pointerdown", (ev) => {
      if (dpLb.scale <= 1) return;
      dpLb.drag = { x: ev.clientX, y: ev.clientY, tx: dpLb.tx, ty: dpLb.ty };
      dpLbTransform();
      ev.preventDefault();
    });
    window.addEventListener("pointermove", (ev) => {
      if (!dpLb.drag) return;
      dpLb.tx = dpLb.drag.tx + (ev.clientX - dpLb.drag.x);
      dpLb.ty = dpLb.drag.ty + (ev.clientY - dpLb.drag.y);
      dpLbTransform();
    });
    window.addEventListener("pointerup", () => {
      if (!dpLb.drag) return;
      dpLb.drag = null;
      dpLbTransform();
    });
  }

  function dpApply(payload, quiet) {
    dpApplyDeviceOptions(payload);
    const m = buildDayModel(payload);
    dp.model = m;
    dp.day = m.day;
    dpEls().enlarge.disabled = m.empty || m.frames.length === 0;
    if (!quiet && dp.slot < 0) dp.slot = m.firstSlot >= 0 ? m.firstSlot : 0;
    if (dp.selected !== null && !m.questions.some((q) => q.id === dp.selected)) dp.selected = null;
    if (dp.evidenceFor !== null && !m.questions.some((q) => q.id === dp.evidenceFor)) dp.evidenceFor = null;
    dpSetPhase(m.empty ? "empty" : "ready");
    dpRenderTimeline();
    dpRenderLegend();
    dpRenderStats();
    dpRenderCursor();
    dpRenderCard();
    dpSchedulePreload();
    if (!quiet) dpAnnounce(m.empty ? "Nothing recorded on " + m.day : "Day " + m.day + " loaded");
  }

  async function refreshDayPlayer(opts) {
    const day = state.tsSelectedDay;
    const e = dpEls();
    if (!day) return;
    const quiet = !!(opts && opts.quiet) && dp.day === day && dp.phase === "ready";
    const token = ++dp.req;
    if (!quiet) {
      const sameDay = dp.day === day;
      cancelAnimationFrame(dp.raf);
      dp.playing = false;
      dpSyncPlay();
      dpHideTip();
      dp.day = day;
      dp.model = null;
      dp.cache.clear();
      dp.queue = [];
      dp.evidenceCache.clear();
      dp.metaKey = null;
      dp.evidenceFor = null;
      if (!sameDay) {
        dp.slot = -1;
        dp.selected = null;
      }
      dpSetPhase("loading");
      dpRenderStats();
      dpZoomReset();
      for (const el of [e.legend, e.pins, e.ruler, e.gaps, e.laneMeet, e.laneAfk, e.laneApps]) el.replaceChildren();
      dpRenderCard();
    }
    e.date.value = day;
    const params = new URLSearchParams();
    if (dp.device) params.set("device", dp.device);
    if (dp.monitor) params.set("monitor", dp.monitor);
    const qs = params.toString();
    try {
      const payload = await fetchJSON(`/api/timesheet/playback/${day}${qs ? "?" + qs : ""}`);
      if (token !== dp.req) return;
      dpApply(payload, quiet);
    } catch (err) {
      // A stored screen the current day/device never captured (400):
      // drop it once and fall back to the dominant monitor (#118).
      if (err.status === 400 && dp.monitor && !quiet) {
        dp.monitor = null;
        setPref("dp-monitor", null);
        refreshDayPlayer({ quiet: false });
        return;
      }
      if (token !== dp.req || quiet) return;
      dp.loadError = err.status ? "http" : "network";
      dpSetPhase("error");
      dpAnnounce("Couldn't load " + day);
    }
  }

  function pauseDayPlayer() {
    if (dp.playing) dpSetPlaying(false);
    dpHideTip();
  }

  function selectTsDay(day) {
    if (!/^\d{4}-\d\d-\d\d$/.test(day)) {
      dpEls().date.value = state.tsSelectedDay || "";
      return;
    }
    state.tsSelectedDay = day;
    const [first, last] = tsMonthRange(state.tsMonthAnchor);
    if (day < isoDate(first) || day > isoDate(last)) {
      const [y, m] = day.split("-").map(Number);
      state.tsMonthAnchor = new Date(y, m - 1, 1);
      refreshTsDays();
    } else {
      renderTsDays();
    }
    refreshTsDay();
    refreshDayPlayer();
  }

  function dayPlayerQuestionChanged() {
    refreshDayPlayer({ quiet: true });
  }

  function dpOnKeydown(event) {
    if (state.view !== "ts" || dp.phase !== "ready") return;
    if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey) return;
    if (event.key === "Escape") {
      if (!dpEls().tip.hidden) { dpHideTip(); return; }
      const active = document.activeElement;
      if (dp.selected !== null && dpEls().card.contains(active) && active.id !== "dp-answer") dpCloseCard(true);
      return;
    }
    const target = event.target;
    if (target instanceof Element && target.id === "dp-scrub") {
      if ((event.key === " " || event.key === "Spacebar") && !event.repeat) { event.preventDefault(); dpToggle(); }
      return;
    }
    if (target instanceof Element && target.closest(DP.INTERACTIVE)) return;
    if (event.key === " " || event.key === "Spacebar") {
      if (event.repeat) return;
      event.preventDefault();
      dpToggle();
    } else if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
      event.preventDefault();
      dpStep(event.key === "ArrowLeft" ? -1 : 1);
    }
  }

  function wireDayPlayer() {
    const e = dpEls();
    e.play.addEventListener("click", dpToggle);
    e.first.addEventListener("click", () => dpStep(dp.model.firstSlot - dp.slot));
    e.last.addEventListener("click", () => dpStep(dp.model.lastSlot - dp.slot));
    e.scrub.addEventListener("pointerdown", () => dpSetPlaying(false));
    e.scrub.addEventListener("pointermove", (ev) => { if (ev.pointerType !== "touch") dpTrackTip(ev); });
    e.scrub.addEventListener("pointerleave", dpHideTipSoon);
    e.scrub.addEventListener("input", () => dpSetSlot(Number(e.scrub.value)));
    e.speedButtons.forEach((btn) => btn.addEventListener("click", () => {
      dp.speed = Number(btn.dataset.speed);
      e.speedButtons.forEach((other) => other.setAttribute("aria-pressed", String(other === btn)));
      dpSchedulePreload();
      if (dp.playing) dpAnnounce("Speed " + dp.speed + " times");
    }));
    e.prevDay.addEventListener("click", () => { if (state.tsSelectedDay) selectTsDay(shiftIsoDate(state.tsSelectedDay, -1)); });
    e.nextDay.addEventListener("click", () => { if (state.tsSelectedDay) selectTsDay(shiftIsoDate(state.tsSelectedDay, 1)); });
    e.date.addEventListener("change", () => selectTsDay(e.date.value));
    e.device.addEventListener("change", () => {
      dp.device = e.device.value || null;
      setPref("dp-device", dp.device);
      // Monitors belong to the machine: drop the picked screen so the
      // server falls back to the new device's dominant one (#118).
      dp.monitor = null;
      setPref("dp-monitor", null);
      dp.cache.clear();
      dp.selected = null;
      dp.evidenceFor = null;
      refreshDayPlayer();
    });
    e.screen.addEventListener("change", () => {
      dp.monitor = e.screen.value || null;
      setPref("dp-monitor", dp.monitor);
      dp.cache.clear();
      refreshDayPlayer();
    });
    dpLbWire();
    dpZoomWire();
    e.tip.addEventListener("pointerenter", () => clearTimeout(dp.hideTimer));
    e.tip.addEventListener("pointerleave", dpHideTip);
    document.addEventListener("keydown", dpOnKeydown);
    new ResizeObserver(() => { dpBuildRuler(); dpLayoutPins(); }).observe(e.tl);
  }

  // -------------------------------------------------------------- wiring

  function wire() {
    $("#rail-machine").addEventListener("click", () => showView("machine"));
    $("#rail-cal").addEventListener("click", () => showView("cal"));
    $("#rail-ts").addEventListener("click", () => showView("ts"));
    $("#refresh-btn").addEventListener("click", refreshAll);
    $("#machine-refresh").addEventListener("click", refreshMachines);
    $("#ts-month-prev").addEventListener("click", () => {
      state.tsMonthAnchor = new Date(state.tsMonthAnchor.getFullYear(), state.tsMonthAnchor.getMonth() - 1, 1);
      refreshTsDays();
    });
    $("#ts-month-next").addEventListener("click", () => {
      state.tsMonthAnchor = new Date(state.tsMonthAnchor.getFullYear(), state.tsMonthAnchor.getMonth() + 1, 1);
      refreshTsDays();
    });
    $("#ts-refresh").addEventListener("click", () => {
      refreshTsDays();
      refreshTsDay();
      refreshTsQuestions();
      refreshDayPlayer();
    });
    $("#ts-approve-all").addEventListener("click", approveAllDay);
    $("#ts-show-all").addEventListener("change", (e) => {
      state.tsShowAllProjects = e.target.checked;
      renderTsRows();
    });
    $("#ts-export-month").addEventListener("change", (e) => {
      $("#ts-export-btn").disabled = !/^\d{4}-\d{2}$/.test(e.target.value);
    });
    $("#ts-export-btn").addEventListener("click", tsExport);
    $("#device-filter").addEventListener("input", (e) => {
      state.filter = e.target.value.trim().toLowerCase();
      renderDeviceList();
    });
    $("#week-prev").addEventListener("click", () => {
      state.weekAnchor = addDays(state.weekAnchor, -7);
      refreshCalendar();
    });
    $("#week-next").addEventListener("click", () => {
      state.weekAnchor = addDays(state.weekAnchor, 7);
      refreshCalendar();
    });
    $("#week-today").addEventListener("click", () => {
      state.weekAnchor = startOfWeek(new Date());
      refreshCalendar();
    });
    $("#month-prev").addEventListener("click", () => {
      state.monthAnchor = new Date(state.monthAnchor.getFullYear(), state.monthAnchor.getMonth() - 1, 1);
      refreshCalendar();
    });
    $("#month-next").addEventListener("click", () => {
      state.monthAnchor = new Date(state.monthAnchor.getFullYear(), state.monthAnchor.getMonth() + 1, 1);
      refreshCalendar();
    });
    document.addEventListener("keydown", (e) => {
      if (e.key === "/" && document.activeElement?.tagName !== "INPUT") {
        e.preventDefault();
        $("#device-filter").focus();
      }
      if (e.ctrlKey && e.key === "1") { e.preventDefault(); showView("machine"); }
      if (e.ctrlKey && e.key === "2") { e.preventDefault(); showView("cal"); }
      if (e.ctrlKey && e.key === "3") { e.preventDefault(); showView("ts"); }
    });
    window.addEventListener("hashchange", () => showView(viewFromHash()));
    wireDayPlayer();
  }

  function init() {
    wire();
    showView(viewFromHash());
    // machine/calendar auto-refresh; the timesheet view is excluded so a
    // half-edited review row is never wiped by a timer (manual refresh only)
    state.nowTimer = setInterval(() => { if (state.view !== "ts") refreshAll(); }, 30000);
    // keep the now-line honest between refreshes
    setInterval(() => { if (state.view === "cal" && state.weekCal) renderWeekGrid(); }, 60000);
  }

  init();
})();
