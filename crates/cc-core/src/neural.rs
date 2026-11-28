//! The Neural Map: a live picture of the server, its containers, the local
//! models, the agents and the connectors, and of requests flowing between them.
//!
//! Two halves:
//! - **Flows.** Anywhere in the backend can call [`flow`] with a path of node
//!   ids ("pocket" → "app" → "agent:3" → "model:qwen3:8b"). They are kept in a
//!   short history and sent to the UI as `neural-flow` events, which the page
//!   animates as pulses along its wires.
//! - **Telemetry.** While someone has the page open, a sampler reads the host
//!   (CPU, memory, disk, network, temperatures), the GPU (`nvidia-smi`), the
//!   loaded Ollama models and the Docker containers every two seconds, and sends
//!   the whole picture as a `neural-tick` event. Nobody watching, no sampling.
//!
//! Every source is optional. On a desktop, or a server without the GPU or the
//! Docker socket proxy, those parts are simply missing and the page says so.
//!
//! Settings (all optional): `CC_HOST_PROC` (the host's /proc mounted into the
//! container, so network and Wi-Fi are the host's), `CC_HOST_NAME_FILE` (the
//! host's /etc/hostname), `CC_DOCKER_URL` (a read-only Docker socket proxy).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::{db, Core};

/// How many flows the page gets when it opens.
const FLOW_HISTORY: usize = 60;
/// Local model answers kept for the tokens/sec chart.
const LLM_HISTORY: usize = 40;
/// Sampling stops this long after the page last asked for a snapshot.
const WATCH_FOR: Duration = Duration::from_secs(45);
const TICK: Duration = Duration::from_secs(2);

/// One request or reply moving through the system.
#[derive(Clone, Debug, Serialize)]
pub struct Flow {
    pub at: String,
    /// Node ids in order, such as ["pocket", "app", "agent:3"].
    pub path: Vec<String>,
    /// "request", "reply", "tool", "approval", "poll", "stt", "error" or "event".
    pub kind: String,
    pub label: String,
}

/// One local model answer, for tokens/sec.
#[derive(Clone, Debug, Serialize)]
pub struct LlmSample {
    pub at: String,
    pub model: String,
    pub prompt_tokens: i64,
    pub output_tokens: i64,
    pub tokens_per_sec: f64,
    pub seconds: f64,
}

#[derive(Default)]
struct State {
    flows: VecDeque<Flow>,
    llm: VecDeque<LlmSample>,
    watched_at: Option<Instant>,
    hw: Value,
    prev_cpu: Option<(u64, u64)>,
    prev_net: Option<(Instant, u64, u64)>,
    prev_ctr: HashMap<String, (u64, u64)>,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(State { hw: json!({}), ..Default::default() }))
}

fn bus() -> &'static broadcast::Sender<Flow> {
    static B: OnceLock<broadcast::Sender<Flow>> = OnceLock::new();
    B.get_or_init(|| broadcast::channel(128).0)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Records a flow and tells the page. Cheap; safe to call from anywhere.
pub fn flow(path: &[&str], kind: &str, label: impl Into<String>) {
    let label: String = label.into();
    let label = if label.chars().count() > 120 { format!("{}…", label.chars().take(119).collect::<String>()) } else { label };
    let f = Flow { at: now(), path: path.iter().map(|s| s.to_string()).collect(), kind: kind.into(), label };
    {
        let mut s = state().lock().unwrap();
        s.flows.push_back(f.clone());
        while s.flows.len() > FLOW_HISTORY {
            s.flows.pop_front();
        }
    }
    let _ = bus().send(f);
}

/// The node an agent is drawn as.
pub fn agent_node(id: i64) -> String {
    format!("agent:{id}")
}

/// The node for a local model; the page falls back to whichever model is loaded.
pub fn model_node(model: &str) -> String {
    format!("model:{}", if model.trim().is_empty() { "local" } else { model.trim() })
}

/// Where a request came from, as a node.
pub fn source_node(source: &str) -> &'static str {
    match source {
        "pocket" => "pocket",
        "voice" => "mic",
        "schedule" | "scheduler" => "scheduler",
        _ => "browser",
    }
}

/// The node a tool reaches.
pub fn tool_node(tool: &str) -> &'static str {
    if tool.starts_with("atera") {
        "atera"
    } else if tool.starts_with("unifi") {
        "unifi"
    } else if tool.starts_with("mail") || tool.ends_with("_email") {
        "mail"
    } else if tool.starts_with("pocket") {
        "pocket"
    } else {
        "db"
    }
}

/// Called with every Ollama answer: model, token counts and Ollama's own timings (nanoseconds).
pub fn record_llm(v: &Value) {
    let output_tokens = v["eval_count"].as_i64().unwrap_or(0);
    let eval_ns = v["eval_duration"].as_f64().unwrap_or(0.0);
    if output_tokens <= 0 || eval_ns <= 0.0 {
        return;
    }
    let sample = LlmSample {
        at: now(),
        model: v["model"].as_str().unwrap_or_default().to_string(),
        prompt_tokens: v["prompt_eval_count"].as_i64().unwrap_or(0),
        output_tokens,
        tokens_per_sec: output_tokens as f64 / (eval_ns / 1e9),
        seconds: v["total_duration"].as_f64().unwrap_or(eval_ns) / 1e9,
    };
    let mut s = state().lock().unwrap();
    s.llm.push_back(sample);
    while s.llm.len() > LLM_HISTORY {
        s.llm.pop_front();
    }
}

/// Forwards flows to the UI and samples telemetry while the page is open.
pub async fn run_loop(core: Arc<Core>) {
    let mut rx = bus().subscribe();
    let forward = core.clone();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(f) => forward.emit("neural-flow", &f),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
    let mut n: u64 = 0;
    loop {
        tokio::time::sleep(TICK).await;
        let watched = state().lock().unwrap().watched_at.is_some_and(|t| t.elapsed() < WATCH_FOR);
        if !watched {
            continue;
        }
        // Containers and services every other tick: Docker's stats take a moment.
        sample(n.is_multiple_of(2)).await;
        n += 1;
        if let Ok(snap) = snapshot_value(&core) {
            core.emit("neural-tick", snap);
        }
    }
}

/// `neural_snapshot`: everything the page draws. Also keeps the sampler running.
pub async fn snapshot(core: &Arc<Core>) -> Result<Value, String> {
    let first = {
        let mut s = state().lock().unwrap();
        let first = s.watched_at.is_none_or(|t| t.elapsed() >= WATCH_FOR);
        s.watched_at = Some(Instant::now());
        first
    };
    if first {
        sample(true).await;
    }
    snapshot_value(core)
}

fn snapshot_value(core: &Arc<Core>) -> Result<Value, String> {
    let (hw, flows, llm) = {
        let s = state().lock().unwrap();
        (s.hw.clone(), s.flows.iter().cloned().collect::<Vec<_>>(), s.llm.iter().cloned().collect::<Vec<_>>())
    };
    let hour_ago = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let recent: Vec<&LlmSample> = llm.iter().filter(|l| l.at > hour_ago).collect();
    let llm_hour = json!({
        "answers": recent.len(),
        "output_tokens": recent.iter().map(|l| l.output_tokens).sum::<i64>(),
        "avg_seconds": if recent.is_empty() { 0.0 } else { recent.iter().map(|l| l.seconds).sum::<f64>() / recent.len() as f64 },
    });
    Ok(json!({
        "at": now(),
        "host": hw["host"],
        "gpu": hw["gpu"],
        "containers": hw["containers"],
        "models": hw["models"],
        "services": hw["services"],
        "llm": { "last": llm.last(), "history": llm, "hour": llm_hour },
        "app": app_state(core)?,
        "flows": flows,
    }))
}

/// Agents, approvals and connectors, from the app's own state.
fn app_state(core: &Arc<Core>) -> Result<Value, String> {
    let e = |e: rusqlite::Error| e.to_string();
    let (agents, runs, approvals, mail) = {
        let conn = core.db.0.lock().unwrap();
        (db::list_agents(&conn).map_err(e)?, db::list_runs(&conn, None, 300).map_err(e)?, db::list_tool_approvals(&conn).map_err(e)?, db::list_accounts(&conn).map_err(e)?)
    };
    let today = chrono::Local::now().date_naive();
    let is_today = |at: &str| chrono::DateTime::parse_from_rfc3339(at).is_ok_and(|t| t.with_timezone(&chrono::Local).date_naive() == today);
    let agents: Vec<Value> = agents
        .iter()
        .map(|a| {
            let mine: Vec<&db::AgentRun> = runs.iter().filter(|r| r.agent_id == a.id).collect();
            let last = mine.first();
            json!({
                "id": a.id,
                "node": agent_node(a.id),
                "name": a.name,
                "provider": a.provider,
                "model": a.model,
                "running": mine.iter().any(|r| r.status == "running"),
                "runs_today": mine.iter().filter(|r| is_today(&r.started_at)).count(),
                "tokens_today": mine.iter().filter(|r| is_today(&r.started_at)).map(|r| r.input_tokens + r.output_tokens).sum::<i64>(),
                "last": last.map(|r| json!({ "status": r.status, "started_at": r.started_at, "finished_at": r.finished_at, "input": clip(&r.input, 140), "source": r.source })),
            })
        })
        .collect();
    let pending: Vec<Value> = approvals
        .iter()
        .filter(|a| a.status == "pending")
        .map(|a| json!({ "id": a.id, "tool": a.tool, "summary": a.summary, "agent_id": a.agent_id, "created_at": a.created_at, "node": tool_node(&a.tool) }))
        .collect();
    let atera = core.atera.snapshot(&core.secrets)?;
    let unifi = core.unifi.snapshot(&core.secrets)?;
    let pocket = core.pocket.snapshot(core)?;
    let sites_down = unifi.sites.iter().filter(|s| s.health == "down").count();
    let sites_warn = unifi.sites.iter().filter(|s| s.health == "warning").count();
    Ok(json!({
        "agents": agents,
        "approvals": pending,
        "connectors": {
            "atera": { "on": atera.has_key, "alerts": atera.alerts.len(), "fetched_at": atera.fetched_at, "error": atera.error },
            "unifi": { "on": unifi.has_key, "sites": unifi.sites.len(), "down": sites_down, "warning": sites_warn,
                       "clients": unifi.sites.iter().map(|s| s.clients as u64).sum::<u64>(), "fetched_at": unifi.fetched_at, "error": unifi.error },
            "mail": { "on": !mail.is_empty(), "accounts": mail.len(), "unread": mail.iter().map(|m| m.unread).sum::<i64>(),
                      "fetched_at": mail.iter().filter_map(|m| m.last_sync_at.clone()).max(), "error": mail.iter().find_map(|m| m.last_error.clone()) },
            "pocket": { "on": pocket.has_key || pocket.has_webhook_secret, "fetched_at": pocket.checked_at, "error": pocket.error,
                        "waiting": pocket.commands.iter().filter(|c| c.status == "pending").count() },
        },
    }))
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

// ---------- Sampling ----------

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn proc_dir() -> String {
    env("CC_HOST_PROC").unwrap_or_else(|| "/proc".into())
}

/// The host's network namespace. With the host's /proc mounted in, pid 1 is the host's init.
fn net_dir() -> String {
    match env("CC_HOST_PROC") {
        Some(p) => format!("{p}/1/net"),
        None => "/proc/net".into(),
    }
}

async fn sample(with_services: bool) {
    let (cpu_prev, net_prev, ctr_prev) = {
        let s = state().lock().unwrap();
        (s.prev_cpu, s.prev_net, s.prev_ctr.clone())
    };
    let host = tokio::task::spawn_blocking(move || read_host(cpu_prev, net_prev)).await.ok();
    let gpu = tokio::task::spawn_blocking(read_gpu).await.ok().flatten();
    let mut s_hw: Option<Services> = None;
    if with_services {
        let (containers, ctr_next) = read_containers(ctr_prev).await;
        let models = read_models().await;
        let services = json!({ "whisper": crate::whisper::status().await.connected, "ollama": !models.is_null() });
        s_hw = Some((containers, models, services, ctr_next));
    }
    let mut s = state().lock().unwrap();
    if let Some((h, cpu, net)) = host {
        s.hw["host"] = h;
        s.prev_cpu = cpu.or(s.prev_cpu);
        s.prev_net = net.or(s.prev_net);
    }
    s.hw["gpu"] = gpu.unwrap_or(Value::Null);
    if let Some((containers, models, services, next)) = s_hw {
        s.hw["containers"] = containers;
        s.hw["models"] = models;
        s.hw["services"] = services;
        s.prev_ctr = next;
    }
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Containers, models, service health, and the container CPU counters for next time.
type Services = (Value, Value, Value, HashMap<String, (u64, u64)>);

type HostRead = (Value, Option<(u64, u64)>, Option<(Instant, u64, u64)>);

fn read_host(cpu_prev: Option<(u64, u64)>, net_prev: Option<(Instant, u64, u64)>) -> HostRead {
    let p = proc_dir();
    // CPU: busy and total jiffies since the last tick.
    let cpu_now = read(&format!("{p}/stat")).and_then(|s| {
        let nums: Vec<u64> = s.lines().next()?.split_whitespace().skip(1).filter_map(|n| n.parse().ok()).collect();
        let idle = nums.get(3)? + nums.get(4).unwrap_or(&0);
        let total: u64 = nums.iter().take(8).sum();
        Some((total - idle, total))
    });
    let cpu_pct = match (cpu_prev, cpu_now) {
        (Some((b0, t0)), Some((b1, t1))) if t1 > t0 => Some(100.0 * (b1 - b0) as f64 / (t1 - t0) as f64),
        _ => None,
    };
    let meminfo = read(&format!("{p}/meminfo")).unwrap_or_default();
    let mem = |k: &str| meminfo.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()).map(|kb| kb * 1024);
    let cpuinfo = read(&format!("{p}/cpuinfo")).unwrap_or_default();
    let cpu_model = cpuinfo.lines().find(|l| l.starts_with("model name")).and_then(|l| l.split(':').nth(1)).map(|s| s.trim().to_string());
    let threads = cpuinfo.lines().filter(|l| l.starts_with("processor")).count();
    let load: Vec<f64> = read(&format!("{p}/loadavg")).map(|s| s.split_whitespace().take(3).filter_map(|n| n.parse().ok()).collect()).unwrap_or_default();
    let uptime = read(&format!("{p}/uptime")).and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok());

    // Network: bytes in and out of every interface but loopback and Docker's own.
    let net_now = read(&format!("{}/dev", net_dir())).map(|s| {
        let (mut rx, mut tx) = (0u64, 0u64);
        for l in s.lines().skip(2) {
            let Some((name, rest)) = l.split_once(':') else { continue };
            let name = name.trim();
            if name == "lo" || name.starts_with("veth") || name.starts_with("docker") || name.starts_with("br-") {
                continue;
            }
            let f: Vec<u64> = rest.split_whitespace().filter_map(|n| n.parse().ok()).collect();
            rx += f.first().copied().unwrap_or(0);
            tx += f.get(8).copied().unwrap_or(0);
        }
        (Instant::now(), rx, tx)
    });
    let net_rate = match (net_prev, net_now) {
        (Some((t0, r0, x0)), Some((t1, r1, x1))) if t1 > t0 && r1 >= r0 && x1 >= x0 => {
            let secs = (t1 - t0).as_secs_f64();
            Some(((r1 - r0) as f64 / secs, (x1 - x0) as f64 / secs))
        }
        _ => None,
    };
    // Wi-Fi signal, when the host is on Wi-Fi.
    let wifi = read(&format!("{}/wireless", net_dir())).and_then(|s| {
        let l = s.lines().nth(2)?;
        let (name, rest) = l.split_once(':')?;
        let f: Vec<&str> = rest.split_whitespace().collect();
        let dbm: f64 = f.get(2)?.trim_end_matches('.').parse().ok()?;
        Some(json!({ "iface": name.trim(), "dbm": dbm }))
    });

    let hostname = env("CC_HOST_NAME_FILE").and_then(|f| read(&f)).or_else(|| read("/etc/hostname")).map(|s| s.trim().to_string());
    let h = json!({
        "hostname": hostname,
        "cpu_model": cpu_model,
        "threads": threads,
        "cpu_pct": cpu_pct,
        "load": load,
        "uptime_secs": uptime,
        "mem_total": mem("MemTotal:"),
        "mem_used": mem("MemTotal:").zip(mem("MemAvailable:")).map(|(t, a)| t.saturating_sub(a)),
        "swap_total": mem("SwapTotal:"),
        "swap_used": mem("SwapTotal:").zip(mem("SwapFree:")).map(|(t, f)| t.saturating_sub(f)),
        "disk": disk(),
        "net_rx_bps": net_rate.map(|r| r.0),
        "net_tx_bps": net_rate.map(|r| r.1),
        "wifi": wifi,
        "temps": temps(),
    });
    (h, cpu_now, net_now)
}

/// Size and use of the disk the app's data lives on.
fn disk() -> Value {
    let dir = env("CC_DATA_DIR").unwrap_or_else(|| ".".into());
    let out = std::process::Command::new("df").args(["-P", "-B1", &dir]).output();
    let Ok(out) = out else { return Value::Null };
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(line) = text.lines().nth(1) else { return Value::Null };
    let f: Vec<&str> = line.split_whitespace().collect();
    match (f.get(1).and_then(|n| n.parse::<u64>().ok()), f.get(2).and_then(|n| n.parse::<u64>().ok())) {
        (Some(total), Some(used)) => json!({ "total": total, "used": used }),
        _ => Value::Null,
    }
}

/// CPU and NVMe temperatures from the kernel's hardware monitors.
fn temps() -> Value {
    let mut out = serde_json::Map::new();
    let Ok(dirs) = std::fs::read_dir("/sys/class/hwmon") else { return Value::Object(out) };
    for d in dirs.flatten() {
        let path = d.path();
        let name = read(&path.join("name").to_string_lossy()).unwrap_or_default().trim().to_string();
        let key = match name.as_str() {
            "k10temp" | "coretemp" | "zenpower" | "cpu_thermal" => "cpu",
            "nvme" => "nvme",
            _ => continue,
        };
        if out.contains_key(key) {
            continue;
        }
        if let Some(t) = read(&path.join("temp1_input").to_string_lossy()).and_then(|s| s.trim().parse::<f64>().ok()) {
            out.insert(key.into(), json!(t / 1000.0));
        }
    }
    Value::Object(out)
}

fn read_gpu() -> Option<Value> {
    let fields = "name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,power.limit,fan.speed,clocks.sm,utilization.memory";
    let out = std::process::Command::new("nvidia-smi").args([&format!("--query-gpu={fields}"), "--format=csv,noheader,nounits"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let f: Vec<String> = text.lines().next()?.split(',').map(|s| s.trim().to_string()).collect();
    let n = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok());
    Some(json!({
        "name": f.first(),
        "util_pct": n(1),
        "mem_used_mb": n(2),
        "mem_total_mb": n(3),
        "temp_c": n(4),
        "power_w": n(5),
        "power_limit_w": n(6),
        "fan_pct": n(7),
        "clock_mhz": n(8),
        "mem_util_pct": n(9),
    }))
}

/// Models Ollama has in memory, and how much of each is on the GPU.
async fn read_models() -> Value {
    let resp = reqwest::Client::new().get(format!("{}/api/ps", crate::ollama::url())).timeout(Duration::from_secs(3)).send().await;
    let Ok(resp) = resp else { return Value::Null };
    let Ok(v) = resp.json::<Value>().await else { return Value::Null };
    let models: Vec<Value> = v["models"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|m| {
            json!({
                "name": m["name"],
                "node": model_node(m["name"].as_str().unwrap_or_default()),
                "size": m["size"],
                "size_vram": m["size_vram"],
                "params": m["details"]["parameter_size"],
                "quant": m["details"]["quantization_level"],
                "expires_at": m["expires_at"],
            })
        })
        .collect();
    json!(models)
}

/// Containers and their CPU, memory and network, from a read-only Docker socket proxy.
async fn read_containers(prev: HashMap<String, (u64, u64)>) -> (Value, HashMap<String, (u64, u64)>) {
    let Some(base) = env("CC_DOCKER_URL") else { return (Value::Null, prev) };
    let base = base.trim_end_matches('/').to_string();
    let client = reqwest::Client::new();
    let list = client.get(format!("{base}/containers/json?all=1")).timeout(Duration::from_secs(4)).send().await;
    let Ok(list) = list else { return (Value::Null, prev) };
    let Ok(list) = list.json::<Vec<Value>>().await else { return (Value::Null, prev) };
    let stats = futures_join(list.iter().filter(|c| c["State"] == "running").map(|c| {
        let id = c["Id"].as_str().unwrap_or_default().to_string();
        let client = client.clone();
        let url = format!("{base}/containers/{id}/stats?stream=false&one-shot=true");
        async move {
            let v = match client.get(url).timeout(Duration::from_secs(4)).send().await {
                Ok(r) => r.json::<Value>().await.ok(),
                Err(_) => None,
            };
            (id, v)
        }
    }))
    .await;
    let mut next = HashMap::new();
    let out: Vec<Value> = list
        .iter()
        .map(|c| {
            let id = c["Id"].as_str().unwrap_or_default();
            let name = c["Labels"]["com.docker.compose.service"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| c["Names"][0].as_str().unwrap_or_default().trim_start_matches('/').to_string());
            let st = stats.iter().find(|(i, _)| i == id).and_then(|(_, v)| v.as_ref());
            let (mut cpu_pct, mut mem, mut rx, mut tx) = (None, None, None, None);
            if let Some(st) = st {
                let total = st["cpu_stats"]["cpu_usage"]["total_usage"].as_u64().unwrap_or(0);
                let system = st["cpu_stats"]["system_cpu_usage"].as_u64().unwrap_or(0);
                let cpus = st["cpu_stats"]["online_cpus"].as_u64().unwrap_or(1).max(1);
                if let Some(&(t0, s0)) = prev.get(id) {
                    if system > s0 && total >= t0 {
                        cpu_pct = Some(100.0 * (total - t0) as f64 / (system - s0) as f64 * cpus as f64);
                    }
                }
                next.insert(id.to_string(), (total, system));
                let usage = st["memory_stats"]["usage"].as_u64().unwrap_or(0);
                let cache = st["memory_stats"]["stats"]["inactive_file"].as_u64().or(st["memory_stats"]["stats"]["cache"].as_u64()).unwrap_or(0);
                mem = Some(usage.saturating_sub(cache));
                if let Some(nets) = st["networks"].as_object() {
                    rx = Some(nets.values().map(|n| n["rx_bytes"].as_u64().unwrap_or(0)).sum::<u64>());
                    tx = Some(nets.values().map(|n| n["tx_bytes"].as_u64().unwrap_or(0)).sum::<u64>());
                }
            }
            json!({
                "name": name,
                "image": c["Image"],
                "state": c["State"],
                "status": c["Status"],
                "cpu_pct": cpu_pct,
                "mem": mem,
                "rx": rx,
                "tx": tx,
            })
        })
        .collect();
    (json!(out), next)
}

/// Runs futures side by side (no extra crates: one task each).
async fn futures_join<F, T>(futs: impl Iterator<Item = F>) -> Vec<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handles: Vec<_> = futs.map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(v) = h.await {
            out.push(v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_llm_speed() {
        record_llm(&json!({ "model": "qwen3:8b", "eval_count": 100, "eval_duration": 2_000_000_000u64, "prompt_eval_count": 50, "total_duration": 3_000_000_000u64 }));
        let s = state().lock().unwrap();
        let last = s.llm.back().unwrap();
        assert_eq!(last.model, "qwen3:8b");
        assert!((last.tokens_per_sec - 50.0).abs() < 0.01);
        assert!((last.seconds - 3.0).abs() < 0.01);
    }

    #[test]
    fn keeps_a_short_flow_history() {
        for i in 0..(FLOW_HISTORY + 5) {
            flow(&["app", "db"], "event", format!("n{i}"));
        }
        let s = state().lock().unwrap();
        assert!(s.flows.len() <= FLOW_HISTORY);
    }

    #[test]
    fn maps_tools_to_nodes() {
        assert_eq!(tool_node("atera_resolve_alert"), "atera");
        assert_eq!(tool_node("unifi_sites"), "unifi");
        assert_eq!(tool_node("send_email"), "mail");
        assert_eq!(tool_node("mail_inbox"), "mail");
        assert_eq!(tool_node("add_todo"), "db");
        assert_eq!(source_node("voice"), "mic");
        assert_eq!(model_node(""), "model:local");
    }

    #[test]
    fn reads_this_machine() {
        let (h, cpu, _) = read_host(None, None);
        if cfg!(target_os = "linux") {
            assert!(cpu.is_some());
            assert!(h["mem_total"].as_u64().unwrap_or(0) > 0);
        }
    }
}
