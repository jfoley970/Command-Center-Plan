// The Neural Map: a Halo 2 ship's-bridge view of the server. A tilted holo-table
// shows how inputs, the edge, the app, the models, the agents and the connectors
// connect, with pulses running along the wires as requests flow. Around it, crew
// stations read out the hardware (Engineering), Cortana and pending clearances
// (AI Core) and the connectors (Comms); the ship's log and the latest sortie run
// along the bottom.
//
// Data: `neural_snapshot` once, then `neural-tick` events every two seconds
// while the page is open, and a `neural-flow` event for every request.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { call, listen } from "../transport";
import { api, errorText } from "../api";
import "@fontsource/saira-stencil-one/latin-400.css";
import "../neural.css";

// ---------- Snapshot types (see crates/cc-core/src/neural.rs) ----------

type Flow = { at: string; path: string[]; kind: string; label: string };
type Container = { name: string; image: string; state: string; status: string; cpu_pct: number | null; mem: number | null; rx: number | null; tx: number | null };
type Model = { name: string; node: string; size: number; size_vram: number; params?: string; quant?: string; expires_at?: string };
type Gpu = {
  name: string; util_pct: number | null; mem_used_mb: number | null; mem_total_mb: number | null; temp_c: number | null;
  power_w: number | null; power_limit_w: number | null; fan_pct: number | null; clock_mhz: number | null;
};
type Host = {
  hostname: string | null; cpu_model: string | null; threads: number; cpu_pct: number | null; load: number[]; uptime_secs: number | null;
  mem_total: number | null; mem_used: number | null; disk: { total: number; used: number } | null;
  net_rx_bps: number | null; net_tx_bps: number | null; wifi: { iface: string; dbm: number } | null; temps: { cpu?: number; nvme?: number };
};
type LlmSample = { at: string; model: string; prompt_tokens: number; output_tokens: number; tokens_per_sec: number; seconds: number };
type AgentInfo = {
  id: number; node: string; name: string; provider: string; model: string; running: boolean; runs_today: number; tokens_today: number;
  last: { status: string; started_at: string; finished_at: string | null; input: string; source: string } | null;
};
type Approval = { id: number; tool: string; summary: string; agent_id: number | null; created_at: string; node: string };
type Conn = { on: boolean; fetched_at: string | null; error: string | null; [k: string]: unknown };
type Snapshot = {
  at: string;
  host: Host | null;
  gpu: Gpu | null;
  containers: Container[] | null;
  models: Model[] | null;
  services: { whisper: boolean; ollama: boolean } | null;
  llm: { last: LlmSample | null; history: LlmSample[]; hour: { answers: number; output_tokens: number; avg_seconds: number } };
  app: { agents: AgentInfo[]; approvals: Approval[]; connectors: { atera: Conn; unifi: Conn; mail: Conn; pocket: Conn } };
  flows: Flow[];
};

// ---------- Formatting ----------

const GB = 1024 ** 3;
const gb = (b: number | null | undefined, d = 1) => (b == null ? "—" : (b / GB).toFixed(d));
const pct = (v: number | null | undefined) => (v == null ? "—" : `${Math.round(v)}%`);
function rate(bps: number | null | undefined) {
  if (bps == null) return "—";
  const bits = bps * 8;
  if (bits >= 1e6) return `${(bits / 1e6).toFixed(1)} Mb/s`;
  if (bits >= 1e3) return `${(bits / 1e3).toFixed(0)} kb/s`;
  return `${bits.toFixed(0)} b/s`;
}
function uptime(s: number | null | undefined) {
  if (s == null) return "—";
  const d = Math.floor(s / 86400), h = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
  return d ? `${d}d ${h}h` : h ? `${h}h ${m}m` : `${m}m`;
}
const clock = (iso: string) => new Date(iso).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false });
const short = (s: string, n: number) => (s.length > n ? s.slice(0, n - 1) + "…" : s);
function ago(iso: string | null | undefined) {
  if (!iso) return "never";
  const s = Math.max(0, (Date.now() - new Date(iso).getTime()) / 1000);
  if (s < 60) return `${Math.round(s)} s ago`;
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  return `${Math.round(s / 3600)} h ago`;
}

// ---------- Colors by kind ----------

const C = { blue: "#62c8ff", amber: "#ffa53a", green: "#5fe0a4", violet: "#b18cff", red: "#ff5a4f", dim: "#3a6f92" };
const KIND_COLOR: Record<string, string> = {
  request: C.amber, reply: C.blue, tool: C.green, approval: C.amber, poll: C.green, stt: C.blue, error: C.red, event: C.blue,
};

// ---------- The graph ----------

type GNode = { id: string; col: number; title: string; status: string; metric: string; color: string; dim?: boolean; hint?: string };
type GEdge = { from: string; to: string; color: string; dashed?: boolean };

const COLS = ["01 · INPUT", "02 · EDGE", "03 · CORE", "04 · INTELLIGENCE", "05 · REACH"];

/** Which node a container belongs to, by its compose service name. */
function containerRole(name: string): string | null {
  const n = name.toLowerCase();
  if (n.includes("caddy")) return "caddy";
  if (n.includes("authentik") || /^(server|worker|postgresql|postgres|redis)$/.test(n)) return "authentik";
  if (n.includes("webui")) return "owui";
  if (n.includes("ollama")) return "ollama";
  if (n.includes("whisper")) return "whisper";
  if (n.includes("cc-server") || n === "app") return "app";
  return null;
}

function buildGraph(s: Snapshot | null): { nodes: GNode[]; edges: GEdge[] } {
  const nodes: GNode[] = [];
  const edges: GEdge[] = [];
  if (!s) return { nodes, edges };
  const ctr = s.containers ?? [];
  const byRole = (role: string) => ctr.filter((c) => containerRole(c.name) === role);
  const up = (cs: Container[]) => cs.length > 0 && cs.every((c) => c.state === "running");
  const cpuOf = (cs: Container[]) => cs.reduce((a, c) => a + (c.cpu_pct ?? 0), 0);
  const memOf = (cs: Container[]) => cs.reduce((a, c) => a + (c.mem ?? 0), 0);
  const ctrStatus = (cs: Container[]) => (cs.length === 0 ? "—" : up(cs) ? "UP" : "DOWN");
  const ctrColor = (cs: Container[], ok = C.green) => (cs.length === 0 ? C.dim : up(cs) ? ok : C.red);
  const conn = s.app.connectors;
  const agents = s.app.agents;
  const local = agents.filter((a) => a.provider === "local");
  const cloud = agents.filter((a) => a.provider !== "local");
  const models = s.models ?? [];
  const last = s.llm.last;

  // 1 · Input
  nodes.push({ id: "pocket", col: 0, title: "POCKET", status: conn.pocket.on ? (conn.pocket.error ? "ERR" : "LINK") : "OFF",
    metric: conn.pocket.on ? `checked ${ago(conn.pocket.fetched_at)}` : "not connected", color: conn.pocket.error ? C.red : C.amber, dim: !conn.pocket.on });
  nodes.push({ id: "mic", col: 0, title: "MIC", status: s.services?.whisper ? "READY" : "IDLE", metric: "push-to-talk", color: C.blue });
  nodes.push({ id: "browser", col: 0, title: "BROWSER", status: "UI", metric: "web · desktop", color: C.blue });
  nodes.push({ id: "scheduler", col: 0, title: "SCHEDULER", status: "OK", metric: "reminders · polls", color: C.blue });

  // 2 · Edge
  const whisper = byRole("whisper");
  nodes.push({ id: "whisper", col: 1, title: "WHISPER", status: s.services?.whisper ? "GPU" : whisper.length ? "LOADING" : "OFF",
    metric: whisper.length ? `${pct(cpuOf(whisper))} cpu · ${gb(memOf(whisper))}G` : "speech to text", color: s.services?.whisper ? C.blue : C.dim, dim: !s.services?.whisper });
  const caddy = byRole("caddy");
  nodes.push({ id: "caddy", col: 1, title: "CADDY", status: ctrStatus(caddy), metric: caddy.length ? `TLS · ${pct(cpuOf(caddy))} cpu` : "reverse proxy", color: ctrColor(caddy), dim: !caddy.length });
  const auth = byRole("authentik");
  nodes.push({ id: "authentik", col: 1, title: "AUTHENTIK", status: ctrStatus(auth), metric: auth.length ? `${auth.length} ctr · ${gb(memOf(auth))}G` : "sign-in · MFA", color: ctrColor(auth), dim: !auth.length });

  // 3 · Core
  const app = byRole("app");
  nodes.push({ id: "app", col: 2, title: "COMMAND CTR", status: "UP", metric: app.length ? `cpu ${pct(cpuOf(app))} · ${gb(memOf(app), 2)}G` : "cc-server", color: C.blue });
  for (const a of local) {
    nodes.push({ id: a.node, col: 2, title: a.name.toUpperCase(), status: a.running ? "THINKING" : "READY",
      metric: `${a.runs_today} runs today`, color: a.running ? C.amber : C.blue, hint: a.last?.input });
  }
  nodes.push({ id: "db", col: 2, title: "SQLITE", status: "OK", metric: "todos · memory", color: C.blue });
  const owui = byRole("owui");
  if (owui.length) nodes.push({ id: "owui", col: 2, title: "OPEN WEBUI", status: ctrStatus(owui), metric: `${gb(memOf(owui), 2)}G ram`, color: ctrColor(owui, C.blue) });

  // 4 · Intelligence
  if (models.length) {
    for (const m of models) {
      const tps = last && last.model === m.name ? `${last.tokens_per_sec.toFixed(0)} T/S` : "LOADED";
      nodes.push({ id: m.node, col: 3, title: m.name.toUpperCase(), status: tps,
        metric: `vram ${gb(m.size_vram)}/${gb(m.size)}G`, color: local.some((a) => a.running) ? C.amber : C.blue });
    }
  } else {
    nodes.push({ id: "model:local", col: 3, title: "OLLAMA", status: s.services?.ollama ? "IDLE" : "OFF",
      metric: s.services?.ollama ? "no model loaded" : "not reachable", color: C.dim, dim: true });
  }
  for (const a of cloud) {
    nodes.push({ id: a.node, col: 3, title: a.name.toUpperCase(), status: a.running ? "RUNNING" : a.runs_today ? `${a.runs_today} TODAY` : "IDLE",
      metric: `${a.provider}${a.model ? " · " + a.model : ""}`, color: a.running ? C.amber : C.violet, dim: !a.running && !a.runs_today, hint: a.last?.input });
  }

  // 5 · Reach
  const at = conn.atera, un = conn.unifi, ml = conn.mail;
  nodes.push({ id: "atera", col: 4, title: "ATERA", status: !at.on ? "OFF" : at.error ? "ERR" : `${at.alerts} ALERT${at.alerts === 1 ? "" : "S"}`,
    metric: at.on ? `polled ${ago(at.fetched_at)}` : "not connected", color: !at.on ? C.dim : at.error ? C.red : (at.alerts as number) > 0 ? C.amber : C.green, dim: !at.on });
  nodes.push({ id: "unifi", col: 4, title: "UNIFI", status: !un.on ? "OFF" : un.error ? "ERR" : `${(un.sites as number) - (un.down as number)}/${un.sites}`,
    metric: un.on ? `${un.clients} clients · ${ago(un.fetched_at)}` : "not connected", color: !un.on ? C.dim : un.error || (un.down as number) > 0 ? C.red : (un.warning as number) > 0 ? C.amber : C.green, dim: !un.on });
  nodes.push({ id: "mail", col: 4, title: "M365 MAIL", status: !ml.on ? "OFF" : ml.error ? "ERR" : `${ml.unread} UNREAD`,
    metric: ml.on ? `synced ${ago(ml.fetched_at)}` : "not connected", color: !ml.on ? C.dim : ml.error ? C.red : C.green, dim: !ml.on });

  // Wires
  const has = new Set(nodes.map((n) => n.id));
  const add = (from: string, to: string, color: string, dashed = false) => has.has(from) && has.has(to) && edges.push({ from, to, color, dashed });
  add("browser", "caddy", C.green);
  add("caddy", "authentik", C.green, true);
  add("caddy", "app", C.green);
  add("caddy", "owui", C.green);
  add("mic", "whisper", C.blue);
  add("whisper", "app", C.blue);
  add("pocket", "app", C.amber);
  add("scheduler", "app", C.blue, true);
  add("app", "db", C.blue, true);
  const modelIds = nodes.filter((n) => n.col === 3 && n.id.startsWith("model:")).map((n) => n.id);
  for (const a of local) {
    add("app", a.node, C.amber);
    for (const m of modelIds) add(a.node, m, C.amber);
    for (const r of ["atera", "unifi", "mail"]) add(a.node, r, C.green, true);
  }
  for (const m of modelIds) add("owui", m, C.blue, true);
  for (const a of cloud) add("app", a.node, C.violet);
  for (const r of ["atera", "unifi", "mail"]) add("app", r, C.green);
  return { nodes, edges };
}

// Holo-table coordinates (SVG viewBox units).
const W = 1000, H = 560, NW = 150, NH = 54, TOP = 50;
function place(nodes: GNode[]) {
  const pos = new Map<string, { x: number; y: number }>();
  for (let c = 0; c < COLS.length; c++) {
    const col = nodes.filter((n) => n.col === c);
    const gap = Math.min(96, (H - TOP - 30) / Math.max(col.length, 1));
    const start = TOP + ((H - TOP) - gap * col.length) / 2 + gap / 2;
    col.forEach((n, i) => pos.set(n.id, { x: 100 + c * 200, y: start + i * gap }));
  }
  return pos;
}
function wirePath(a: { x: number; y: number }, b: { x: number; y: number }) {
  if (Math.abs(a.x - b.x) < 1) {
    // Same column: a bracket out to the left.
    const x = a.x - NW / 2 - 14;
    return `M${a.x - NW / 2},${a.y} H${x} V${b.y} H${b.x - NW / 2}`;
  }
  const x1 = a.x + NW / 2, x2 = b.x - NW / 2;
  const mx = (x1 + x2) / 2;
  return `M${x1},${a.y} C${mx},${a.y} ${mx},${b.y} ${x2},${b.y}`;
}

/** Turns a flow's node ids into ones on the table: unknown models go to the loaded model. */
function resolve(id: string, ids: Set<string>, fallbackModel: string | null) {
  if (ids.has(id)) return id;
  if (id.startsWith("model:")) {
    const name = id.slice(6);
    for (const k of ids) if (k.startsWith("model:") && (k.slice(6).startsWith(name.split(":")[0]) || name === "local")) return k;
    return fallbackModel;
  }
  return null;
}

// ---------- Small parts ----------

function Seg({ value, color = C.blue, n = 22 }: { value: number | null | undefined; color?: string; n?: number }) {
  const v = Math.max(0, Math.min(1, value ?? 0));
  return (
    <div className="nm-seg" style={{ ["--c" as string]: color }}>
      {Array.from({ length: n }, (_, i) => <i key={i} className={i / n < v ? "f" : ""} />)}
    </div>
  );
}

function Gauge({ label, value, frac, color }: { label: string; value: string; frac: number | null | undefined; color?: string }) {
  return (
    <div className="nm-gauge">
      <div className="nm-row"><span>{label}</span><b>{value}</b></div>
      <Seg value={frac} color={frac != null && frac > 0.9 ? C.red : color} />
    </div>
  );
}

function Spark({ values, color = C.amber }: { values: number[]; color?: string }) {
  if (values.length < 2) return <div className="nm-muted nm-small">Waiting for answers…</div>;
  const w = 220, h = 36, max = Math.max(...values) * 1.1, min = Math.min(...values) * 0.6;
  const pts = values.map((v, i) => `${(i * w) / (values.length - 1)},${h - 3 - ((v - min) / (max - min || 1)) * (h - 6)}`).join(" ");
  return (
    <svg className="nm-spark" viewBox={`0 0 ${w} ${h}`} preserveAspectRatio="none">
      <polyline points={`0,${h} ${pts} ${w},${h}`} fill={color} opacity={0.07} />
      <polyline points={pts} fill="none" stroke={color} strokeWidth={1.4} />
    </svg>
  );
}

function Station({ title, dot = C.green, className = "", children }: { title: string; dot?: string; className?: string; children: React.ReactNode }) {
  return (
    <section className={`nm-bezel ${className}`}>
      <span className="nm-rivet tl" /><span className="nm-rivet tr" /><span className="nm-rivet bl" /><span className="nm-rivet br" />
      <h2 className="nm-sth"><i style={{ background: dot, boxShadow: `0 0 8px ${dot}` }} />{title}</h2>
      <div className="nm-screen">{children}</div>
    </section>
  );
}

// ---------- The page ----------

type Pulse = { el: SVGCircleElement; trail: SVGCircleElement; path: SVGPathElement; reverse: boolean; start: number; dur: number };

export default function NeuralMap() {
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [flows, setFlows] = useState<Flow[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<number | null>(null);
  const [now, setNow] = useState(() => new Date());
  const [lit, setLit] = useState<Record<string, number>>({});
  const pathRefs = useRef(new Map<string, SVGPathElement>());
  const pulseLayer = useRef<SVGGElement>(null);
  const pulses = useRef<Pulse[]>([]);

  const load = useCallback(() => {
    call<Snapshot>("neural_snapshot")
      .then((s) => {
        setSnap(s);
        setFlows(s.flows);
        setError(null);
      })
      .catch((e) => setError(errorText(e)));
  }, []);

  // Snapshot now and every 20 s (that keeps the server sampling); ticks in between.
  useEffect(() => {
    load();
    const t = setInterval(load, 20_000);
    const c = setInterval(() => setNow(new Date()), 1000);
    const tick = listen<Snapshot>("neural-tick", (e) => e.payload && setSnap(e.payload));
    return () => {
      clearInterval(t);
      clearInterval(c);
      tick.then((f) => f());
    };
  }, [load]);

  const graph = useMemo(() => buildGraph(snap), [snap]);
  const pos = useMemo(() => place(graph.nodes), [graph]);
  const ids = useMemo(() => new Set(graph.nodes.map((n) => n.id)), [graph]);
  const fallbackModel = graph.nodes.find((n) => n.id.startsWith("model:"))?.id ?? null;
  const graphRef = useRef({ ids, edges: graph.edges, fallbackModel });
  graphRef.current = { ids, edges: graph.edges, fallbackModel };

  // A flow: light its nodes and send a pulse down each wire in turn.
  const animate = useCallback((f: Flow) => {
    const { ids, fallbackModel } = graphRef.current;
    const path = f.path.map((p) => resolve(p, ids, fallbackModel)).filter((p): p is string => !!p);
    const color = KIND_COLOR[f.kind] ?? C.blue;
    const t0 = performance.now();
    setLit((l) => {
      const next = { ...l };
      path.forEach((p, i) => (next[p] = Date.now() + i * 450));
      return next;
    });
    const layer = pulseLayer.current;
    if (!layer) return;
    for (let i = 0; i + 1 < path.length; i++) {
      const fwd = pathRefs.current.get(`${path[i]}>${path[i + 1]}`);
      const back = pathRefs.current.get(`${path[i + 1]}>${path[i]}`);
      const el = fwd ?? back;
      if (!el) continue;
      const mk = (r: number, op: number) => {
        const c = document.createElementNS("http://www.w3.org/2000/svg", "circle");
        c.setAttribute("r", String(r));
        c.setAttribute("fill", color);
        c.setAttribute("opacity", String(op));
        c.setAttribute("filter", "url(#nm-glow)");
        layer.appendChild(c);
        return c;
      };
      pulses.current.push({ el: mk(4.5, 1), trail: mk(9, 0.3), path: el, reverse: !fwd, start: t0 + i * 450, dur: 650 });
    }
  }, []);

  useEffect(() => {
    const un = listen<Flow>("neural-flow", (e) => {
      if (!e.payload) return;
      setFlows((fs) => [...fs.slice(-59), e.payload]);
      animate(e.payload);
    });
    return () => void un.then((f) => f());
  }, [animate]);

  // One animation loop moves every pulse.
  useEffect(() => {
    let raf = 0;
    const step = (t: number) => {
      pulses.current = pulses.current.filter((p) => {
        const k = (t - p.start) / p.dur;
        if (k > 1) {
          p.el.remove();
          p.trail.remove();
          return false;
        }
        const vis = k >= 0 && p.path.isConnected;
        p.el.style.display = p.trail.style.display = vis ? "" : "none";
        if (vis) {
          const len = p.path.getTotalLength();
          const at = p.path.getPointAtLength((p.reverse ? 1 - k : k) * len);
          p.el.setAttribute("cx", String(at.x));
          p.el.setAttribute("cy", String(at.y));
          p.trail.setAttribute("cx", String(at.x));
          p.trail.setAttribute("cy", String(at.y));
        }
        return true;
      });
      raf = requestAnimationFrame(step);
    };
    raf = requestAnimationFrame(step);
    return () => cancelAnimationFrame(raf);
  }, []);

  // Lit nodes fade after a few seconds.
  useEffect(() => {
    const t = setInterval(() => setLit((l) => Object.fromEntries(Object.entries(l).filter(([, until]) => Date.now() - until < 3500))), 1000);
    return () => clearInterval(t);
  }, []);

  const decide = async (id: number, approve: boolean) => {
    setBusy(id);
    try {
      await (approve ? api.approveTool(id) : api.rejectTool(id));
      load();
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(null);
    }
  };

  // ----- Readouts -----
  const host = snap?.host, gpu = snap?.gpu;
  const approvals = snap?.app.approvals ?? [];
  const ctr = snap?.containers ?? null;
  const ctrDown = ctr?.filter((c) => c.state !== "running" || /unhealthy/i.test(c.status)) ?? [];
  const conns = snap ? Object.entries(snap.app.connectors) : [];
  const connErr = conns.filter(([, c]) => c.on && c.error);
  const hot = (gpu?.temp_c ?? 0) >= 83 || (gpu && gpu.mem_total_mb ? (gpu.mem_used_mb ?? 0) / gpu.mem_total_mb > 0.95 : false);
  const condition = !snap ? "STANDBY" : ctrDown.length || connErr.length ? "RED" : approvals.length || hot ? "AMBER" : "GREEN";
  const condNote = !snap
    ? "linking…"
    : ctrDown.length
      ? `${ctrDown.length} container${ctrDown.length > 1 ? "s" : ""} down`
      : connErr.length
        ? `${connErr.map(([k]) => k.toUpperCase()).join(", ")} error`
        : approvals.length
          ? `${approvals.length} clearance${approvals.length > 1 ? "s" : ""} pending`
          : hot
            ? "GPU running hot"
            : "all systems nominal";

  const cortana = snap?.app.agents.find((a) => a.provider === "local" && a.name.toLowerCase().includes("cortana")) ?? snap?.app.agents.find((a) => a.provider === "local");
  const tps = (snap?.llm.history ?? []).map((l) => l.tokens_per_sec);

  // The latest sortie: the last request and what followed it, up to its reply.
  const sortie = useMemo(() => {
    let i = flows.length - 1;
    while (i >= 0 && flows[i].kind !== "request") i--;
    if (i < 0) return null;
    // A transcription just before belongs to it.
    const begin = i > 0 && flows[i - 1].kind === "stt" && new Date(flows[i].at).getTime() - new Date(flows[i - 1].at).getTime() < 8000 ? i - 1 : i;
    const steps: Flow[] = [];
    for (let j = begin; j < flows.length; j++) {
      if (j > i && flows[j].kind === "request") break;
      if (flows[j].kind === "poll") continue;
      steps.push(flows[j]);
      if (j > i && (flows[j].kind === "reply" || flows[j].kind === "error")) break;
    }
    const t0 = new Date(steps[0].at).getTime();
    const done = steps.some((s, k) => k > 0 && (s.kind === "reply" || s.kind === "error"));
    const end = done ? new Date(steps[steps.length - 1].at).getTime() : Math.max(Date.now(), t0 + 1000);
    return { request: flows[i], steps, t0, span: Math.max(end - t0, 1000), done };
  }, [flows, now]); // eslint-disable-line react-hooks/exhaustive-deps

  const log = [...flows].reverse().slice(0, 40);
  const nodeTitle = (id: string) => graph.nodes.find((n) => n.id === id)?.title ?? id.replace(/^\w+:/, "").toUpperCase();

  return (
    <div className="nm">
      {/* Condition bar */}
      <header className="nm-bezel nm-top">
        <span className="nm-rivet tl" /><span className="nm-rivet tr" /><span className="nm-rivet bl" /><span className="nm-rivet br" />
        <div>
          <h1 className="nm-title">NEURAL MAP <small>// BRIDGE</small></h1>
          <div className="nm-sub">
            {(host?.hostname ?? "server").toUpperCase()} · UP {uptime(host?.uptime_secs)} · {ctr ? `${ctr.filter((c) => c.state === "running").length}/${ctr.length} CONTAINERS` : "CONTAINERS N/A"}
          </div>
        </div>
        <div className={`nm-condition c-${condition.toLowerCase()}`} role="status">
          <div><b>CONDITION {condition}</b><span> · {condNote}</span></div>
        </div>
        <div className="nm-clock">
          <b>{now.toLocaleTimeString([], { hour12: false })}</b>
          <span>{now.toLocaleDateString([], { weekday: "short", day: "2-digit", month: "short" }).toUpperCase()}</span>
        </div>
      </header>
      {error && <div className="notice bad nm-error" role="alert">{error}</div>}

      {/* Engineering */}
      <Station title="ENGINEERING" className="nm-eng" dot={hot ? C.amber : C.green}>
        <div className="nm-cap">REACTOR · {gpu?.name?.replace(/^NVIDIA (GeForce )?/i, "").toUpperCase() ?? "NO GPU READING"}</div>
        {gpu ? (
          <>
            <Gauge label="GPU UTIL" value={pct(gpu.util_pct)} frac={(gpu.util_pct ?? 0) / 100} color={C.amber} />
            <Gauge label="VRAM" value={`${((gpu.mem_used_mb ?? 0) / 1024).toFixed(1)} / ${((gpu.mem_total_mb ?? 0) / 1024).toFixed(1)} GB`} frac={gpu.mem_total_mb ? (gpu.mem_used_mb ?? 0) / gpu.mem_total_mb : null} />
            <Gauge label="CORE TEMP" value={gpu.temp_c == null ? "—" : `${gpu.temp_c} °C`} frac={(gpu.temp_c ?? 0) / 100} color={C.amber} />
            <Gauge label="POWER" value={`${Math.round(gpu.power_w ?? 0)} / ${Math.round(gpu.power_limit_w ?? 0)} W`} frac={gpu.power_limit_w ? (gpu.power_w ?? 0) / gpu.power_limit_w : null} />
            <Gauge label="FAN · CLOCK" value={`${pct(gpu.fan_pct)} · ${gpu.clock_mhz ?? "—"} MHz`} frac={(gpu.fan_pct ?? 0) / 100} />
          </>
        ) : (
          <p className="nm-muted nm-small">The server can't read the GPU. On jarvis, cc-server needs the GPU utility access in docker-compose.gpu.yml.</p>
        )}
        <div className="nm-cap" style={{ marginTop: 14 }}>HULL · {host?.cpu_model?.replace(/ \d+-Core Processor/i, "").toUpperCase() ?? "HOST"}</div>
        <Gauge label={`CPU · ${host?.threads ?? "—"} THREADS`} value={`${pct(host?.cpu_pct)}${host?.temps.cpu != null ? ` · ${Math.round(host.temps.cpu)} °C` : ""}`} frac={(host?.cpu_pct ?? 0) / 100} color={C.green} />
        <Gauge label="RAM" value={`${gb(host?.mem_used)} / ${gb(host?.mem_total, 0)} GB`} frac={host?.mem_total ? (host.mem_used ?? 0) / host.mem_total : null} />
        <Gauge label={`DISK${host?.temps.nvme != null ? ` · ${Math.round(host.temps.nvme)} °C` : ""}`} value={host?.disk ? `${gb(host.disk.used, 0)} / ${gb(host.disk.total, 0)} GB` : "—"} frac={host?.disk ? host.disk.used / host.disk.total : null} />
        <Gauge label="NET" value={`↓${rate(host?.net_rx_bps)} ↑${rate(host?.net_tx_bps)}`} frac={Math.min(1, ((host?.net_rx_bps ?? 0) * 8) / 100e6)} />
        {host?.wifi && <Gauge label={`WI-FI · ${host.wifi.iface}`} value={`${host.wifi.dbm} dBm`} frac={Math.max(0, Math.min(1, (host.wifi.dbm + 90) / 60))} color={host.wifi.dbm < -67 ? C.amber : C.green} />}
        <div className="nm-row nm-gap"><span>LOAD</span><b>{host?.load.map((l) => l.toFixed(2)).join(" ") ?? "—"}</b></div>
        <div className="nm-cap" style={{ marginTop: 12 }}>CONTAINERS</div>
        {ctr ? (
          <div className="nm-ctrs">
            {ctr.map((c) => (
              <div key={c.name} className="nm-row" title={c.status}>
                <span><i className="nm-led" style={{ background: c.state === "running" && !/unhealthy/i.test(c.status) ? C.green : C.red }} />{short(c.name, 18)}</span>
                <b>{c.cpu_pct == null ? "—" : `${c.cpu_pct.toFixed(0)}%`} · {c.mem == null ? "—" : c.mem > GB ? `${gb(c.mem)}G` : `${Math.round(c.mem / 1024 ** 2)}M`}</b>
              </div>
            ))}
          </div>
        ) : (
          <p className="nm-muted nm-small">Container stats need the read-only Docker proxy (docker-proxy in deploy/docker-compose.yml).</p>
        )}
      </Station>

      {/* Holo-table */}
      <section className="nm-table" aria-label="System map">
        <div className="nm-holo">
          <svg viewBox={`0 0 ${W} ${H}`} className="nm-svg">
            <defs>
              <filter id="nm-glow" x="-50%" y="-50%" width="200%" height="200%"><feGaussianBlur stdDeviation="3" result="b" /><feMerge><feMergeNode in="b" /><feMergeNode in="SourceGraphic" /></feMerge></filter>
              <pattern id="nm-grid" width="40" height="40" patternUnits="userSpaceOnUse"><path d="M40 0H0V40" fill="none" stroke="rgba(98,200,255,.12)" /></pattern>
            </defs>
            <rect x="0" y="0" width={W} height={H} fill="url(#nm-grid)" stroke="rgba(98,200,255,.35)" />
            {COLS.map((c, i) => <text key={c} className="nm-colhead" x={30 + i * 200} y={26}>{c}</text>)}
            {graph.edges.map((e) => {
              const a = pos.get(e.from), b = pos.get(e.to);
              if (!a || !b) return null;
              const key = `${e.from}>${e.to}`;
              const hotEdge = lit[e.from] && lit[e.to];
              return (
                <path key={key} ref={(el) => { if (el) pathRefs.current.set(key, el); else pathRefs.current.delete(key); }}
                  d={wirePath(a, b)} fill="none" stroke={e.color} strokeWidth={hotEdge ? 2 : 1.1} opacity={hotEdge ? 0.9 : 0.3}
                  strokeDasharray={e.dashed ? "4 4" : undefined} filter={hotEdge ? "url(#nm-glow)" : undefined} />
              );
            })}
            {graph.nodes.map((n) => {
              const p = pos.get(n.id)!;
              const on = !!lit[n.id];
              const color = on ? C.amber : n.color;
              return (
                <g key={n.id} className={`nm-node${n.dim ? " dim" : ""}${on ? " lit" : ""}`} transform={`translate(${p.x - NW / 2},${p.y - NH / 2})`} style={{ ["--c" as string]: color }}>
                  <title>{n.hint ? `${n.title}: ${n.hint}` : n.title}</title>
                  <rect width={NW} height={NH} />
                  <rect className="nm-node-bar" width={3} height={NH} />
                  <text className="nm-node-t" x={10} y={19}>{short(n.title, 13)}</text>
                  <text className="nm-node-s" x={NW - 8} y={19} textAnchor="end">{short(n.status, 9)}</text>
                  <text className="nm-node-m" x={10} y={40}>{short(n.metric, 24)}</text>
                </g>
              );
            })}
            <g ref={pulseLayer} />
          </svg>
        </div>
        <div className="nm-projector"><span className="nm-plate">HOLO-TABLE // TOPOLOGY</span></div>
      </section>

      {/* AI Core */}
      <Station title={`AI CORE · ${(cortana?.name ?? "LOCAL AI").toUpperCase()}`} className="nm-ai" dot={approvals.length || cortana?.running ? C.amber : C.green}>
        {cortana?.last ? (
          <>
            <div className="nm-quote">“{short(cortana.last.input, 110)}”</div>
            <div className="nm-small nm-muted">{cortana.running ? "thinking now" : `${cortana.last.status} · ${ago(cortana.last.finished_at ?? cortana.last.started_at)}`} · via {cortana.last.source}</div>
          </>
        ) : (
          <div className="nm-small nm-muted">No requests yet.</div>
        )}
        <div className="nm-row nm-gap"><span>TOKENS / SEC</span><b style={{ color: C.amber }}>{snap?.llm.last ? snap.llm.last.tokens_per_sec.toFixed(1) : "—"}</b></div>
        <Spark values={tps} />
        <div className="nm-row"><span>LAST HOUR</span><b>{snap?.llm.hour.answers ?? 0} answers · {(snap?.llm.hour.output_tokens ?? 0).toLocaleString()} tok</b></div>
        <div className="nm-cap" style={{ marginTop: 10, color: approvals.length ? C.amber : undefined }}>
          {approvals.length ? `◆ ${approvals.length} AWAITING CLEARANCE` : "NO CLEARANCE PENDING"}
        </div>
        {approvals.slice(0, 3).map((a) => (
          <div key={a.id} className="nm-approval">
            <div className="nm-small">{short(a.summary, 90)}</div>
            <div className="nm-btns">
              <button className="nm-clear" disabled={busy === a.id} onClick={() => decide(a.id, true)}><span>CLEAR</span></button>
              <button className="nm-abort" disabled={busy === a.id} onClick={() => decide(a.id, false)}>ABORT</button>
            </div>
          </div>
        ))}
      </Station>

      {/* Comms */}
      <Station title="COMMS · CONNECTORS" className="nm-comms">
        {conns.map(([k, c]) => (
          <div key={k} className="nm-row" title={c.error ?? undefined}>
            <span><i className="nm-led" style={{ background: !c.on ? C.dim : c.error ? C.red : C.green }} />{k === "mail" ? "M365" : k.toUpperCase()}</span>
            <b>{!c.on ? "off" : c.error ? "error" : ago(c.fetched_at)}</b>
          </div>
        ))}
        <div className="nm-cap" style={{ marginTop: 10 }}>AGENTS</div>
        {(snap?.app.agents ?? []).map((a) => (
          <div key={a.id} className="nm-row">
            <span><i className="nm-led" style={{ background: a.running ? C.amber : a.provider === "local" ? C.blue : C.violet }} />{short(a.name, 16)}</span>
            <b>{a.running ? "running" : `${a.runs_today} today`}</b>
          </div>
        ))}
      </Station>

      {/* Ship's log */}
      <Station title="SHIP'S LOG" className="nm-log">
        {log.length === 0 && <div className="nm-muted nm-small">Quiet. Requests, tools and polls show up here as they happen.</div>}
        {log.map((f, i) => (
          <div key={`${f.at}-${i}`} className="nm-ev">
            <span className="t">{clock(f.at)}</span>
            <b style={{ color: KIND_COLOR[f.kind] ?? C.blue }}>{f.path.map(nodeTitle).slice(0, 4).join(" → ")}</b>
            <span>{f.label}</span>
          </div>
        ))}
      </Station>

      {/* Sortie trace */}
      <Station title={sortie ? `SORTIE · ${sortie.done ? `${(sortie.span / 1000).toFixed(2)} s` : "IN FLIGHT"}` : "SORTIE · NONE YET"} className="nm-trace" dot={sortie && !sortie.done ? C.amber : C.green}>
        {sortie ? (
          <>
            <div className="nm-quote">“{short(sortie.request.label, 120)}”</div>
            {sortie.steps.map((s, k) => {
              const t = new Date(s.at).getTime() - sortie.t0;
              const nextT = k + 1 < sortie.steps.length ? new Date(sortie.steps[k + 1].at).getTime() - sortie.t0 : sortie.span;
              const color = KIND_COLOR[s.kind] ?? C.blue;
              return (
                <div key={k} className="nm-wf">
                  <span>{short(`${s.kind} · ${s.path.map(nodeTitle).slice(-1)[0]}`, 22)}</span>
                  <span className="nm-bar">
                    <i style={{ left: `${(t / sortie.span) * 100}%`, width: `${Math.max(1.5, ((nextT - t) / sortie.span) * 100)}%`, background: color, boxShadow: `0 0 6px ${color}` }} />
                  </span>
                </div>
              );
            })}
            <div className="nm-axis"><span>T+0</span><span>{(sortie.span / 2000).toFixed(1)} s</span><span>{(sortie.span / 1000).toFixed(1)} s</span></div>
          </>
        ) : (
          <div className="nm-muted nm-small">Ask an agent, say “Cortana, …” or use the mic, and its path through the system is traced here.</div>
        )}
      </Station>
    </div>
  );
}
