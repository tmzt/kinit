//! Live unit/group/daemon status, exported for `kinit-ctl status` (Agent Gamma).
//!
//! PID 1 keeps the status model in memory and serializes it to
//! `/run/kinit/status` (on the `/run` tmpfs) every time a unit changes state.
//! `kinit-ctl status` is a separate process, so it reads that file back and
//! renders a tree. A file is the right vehicle here — the number of units is
//! variable and would not fit the fixed `#[repr(C)]` control block.
//!
//! The on-disk form is a tab-separated, line-per-record text format (so it is
//! also human-readable with `cat /run/kinit/status`); the same binary both
//! writes and parses it.

use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock};

use crate::proc::Exit;

pub const STATUS_PATH: &str = "/run/kinit/status";
const TMP_PATH: &str = "/run/kinit/status.tmp";

/// State of a single executable unit (sequential or group script).
#[derive(Clone, Copy, PartialEq)]
pub enum UnitState {
    Pending,
    Running,
    Ok,
    Fail(i32),
    Signal(i32),
}

impl UnitState {
    pub fn from_exit(e: Exit) -> UnitState {
        match e {
            Exit::Code(0) => UnitState::Ok,
            Exit::Code(c) => UnitState::Fail(c),
            Exit::Signal(s) => UnitState::Signal(s),
        }
    }
}

/// State of a supervised daemon.
#[derive(Clone, Copy, PartialEq)]
pub enum DaemonState {
    Starting,
    Up,
    Down,
    Stopped,
    CrashLoop,
}

#[derive(Clone)]
struct Unit {
    key: String,
    state: UnitState,
}

#[derive(Clone)]
struct Group {
    name: String,
    complete: bool,
    units: Vec<Unit>,
}

#[derive(Clone)]
struct Daemon {
    name: String,
    state: DaemonState,
    pid: i32,
    restarts: u32,
}

#[derive(Default, Clone)]
struct Model {
    seq: Vec<Unit>,
    groups: Vec<Group>,
    daemons: Vec<Daemon>,
}

fn model() -> &'static Mutex<Model> {
    static M: OnceLock<Mutex<Model>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(Model::default()))
}

/// Mutate the model under lock, then atomically rewrite the status file.
fn update(f: impl FnOnce(&mut Model)) {
    let text = {
        let mut m = model().lock().unwrap_or_else(|e| e.into_inner());
        f(&mut m);
        serialize(&m)
    };
    // Write + rename so a concurrent reader never sees a half-written file.
    if std::fs::write(TMP_PATH, text.as_bytes()).is_ok() {
        let _ = std::fs::rename(TMP_PATH, STATUS_PATH);
    }
}

// ---------------------------------------------------------------------------
// producer API (PID 1 side)
// ---------------------------------------------------------------------------

/// Seed the sequential queue with all unit keys in Pending state.
pub fn seq_register(keys: &[String]) {
    update(|m| {
        m.seq = keys
            .iter()
            .map(|k| Unit { key: k.clone(), state: UnitState::Pending })
            .collect();
    });
}

/// Transition a sequential unit.
pub fn seq_set(key: &str, state: UnitState) {
    update(|m| {
        if let Some(u) = m.seq.iter_mut().find(|u| u.key == key) {
            u.state = state;
        }
    });
}

/// Register a parallel group with its unit keys (all Pending).
pub fn group_register(name: &str, keys: &[String]) {
    update(|m| {
        let units = keys
            .iter()
            .map(|k| Unit { key: k.clone(), state: UnitState::Pending })
            .collect();
        match m.groups.iter_mut().find(|g| g.name == name) {
            Some(g) => {
                g.units = units;
                g.complete = false;
            }
            None => m.groups.push(Group { name: name.to_string(), complete: false, units }),
        }
    });
}

/// Transition a unit inside a group.
pub fn group_unit(name: &str, key: &str, state: UnitState) {
    update(|m| {
        if let Some(g) = m.groups.iter_mut().find(|g| g.name == name) {
            if let Some(u) = g.units.iter_mut().find(|u| u.key == key) {
                u.state = state;
            }
        }
    });
}

/// Mark a group as fully drained.
pub fn group_complete(name: &str) {
    update(|m| {
        if let Some(g) = m.groups.iter_mut().find(|g| g.name == name) {
            g.complete = true;
        }
    });
}

/// Upsert a daemon's state.
pub fn daemon_set(name: &str, state: DaemonState, pid: i32, restarts: u32) {
    update(|m| match m.daemons.iter_mut().find(|d| d.name == name) {
        Some(d) => {
            d.state = state;
            d.pid = pid;
            d.restarts = restarts;
        }
        None => m.daemons.push(Daemon { name: name.to_string(), state, pid, restarts }),
    });
}

// ---------------------------------------------------------------------------
// serialization
// ---------------------------------------------------------------------------

fn enc_unit(s: UnitState) -> String {
    match s {
        UnitState::Pending => "pending".into(),
        UnitState::Running => "running".into(),
        UnitState::Ok => "ok".into(),
        UnitState::Fail(c) => format!("fail:{c}"),
        UnitState::Signal(s) => format!("signal:{s}"),
    }
}

fn dec_unit(s: &str) -> UnitState {
    match s {
        "pending" => UnitState::Pending,
        "running" => UnitState::Running,
        "ok" => UnitState::Ok,
        other => {
            if let Some(n) = other.strip_prefix("fail:") {
                UnitState::Fail(n.parse().unwrap_or(-1))
            } else if let Some(n) = other.strip_prefix("signal:") {
                UnitState::Signal(n.parse().unwrap_or(-1))
            } else {
                UnitState::Pending
            }
        }
    }
}

fn enc_daemon(s: DaemonState) -> &'static str {
    match s {
        DaemonState::Starting => "starting",
        DaemonState::Up => "up",
        DaemonState::Down => "down",
        DaemonState::Stopped => "stopped",
        DaemonState::CrashLoop => "crashloop",
    }
}

fn dec_daemon(s: &str) -> DaemonState {
    match s {
        "up" => DaemonState::Up,
        "down" => DaemonState::Down,
        "stopped" => DaemonState::Stopped,
        "crashloop" => DaemonState::CrashLoop,
        _ => DaemonState::Starting,
    }
}

fn serialize(m: &Model) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "V\t1");
    for u in &m.seq {
        let _ = writeln!(s, "SEQ\t{}\t{}", enc_unit(u.state), u.key);
    }
    for g in &m.groups {
        let _ = writeln!(s, "GRP\t{}\t{}", g.name, if g.complete { "complete" } else { "running" });
        for u in &g.units {
            let _ = writeln!(s, "GUNIT\t{}\t{}\t{}", g.name, enc_unit(u.state), u.key);
        }
    }
    for d in &m.daemons {
        let _ = writeln!(s, "DAEMON\t{}\t{}\t{}\t{}", d.name, enc_daemon(d.state), d.pid, d.restarts);
    }
    s
}

fn parse(text: &str) -> Model {
    let mut m = Model::default();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.first().copied() {
            Some("SEQ") if f.len() >= 3 => {
                m.seq.push(Unit { key: f[2].to_string(), state: dec_unit(f[1]) });
            }
            Some("GRP") if f.len() >= 3 => {
                m.groups.push(Group {
                    name: f[1].to_string(),
                    complete: f[2] == "complete",
                    units: Vec::new(),
                });
            }
            Some("GUNIT") if f.len() >= 4 => {
                if let Some(g) = m.groups.iter_mut().find(|g| g.name == f[1]) {
                    g.units.push(Unit { key: f[3].to_string(), state: dec_unit(f[2]) });
                }
            }
            Some("DAEMON") if f.len() >= 5 => {
                m.daemons.push(Daemon {
                    name: f[1].to_string(),
                    state: dec_daemon(f[2]),
                    pid: f[3].parse().unwrap_or(-1),
                    restarts: f[4].parse().unwrap_or(0),
                });
            }
            _ => {}
        }
    }
    m
}

// ---------------------------------------------------------------------------
// rendering (kinit-ctl side)
// ---------------------------------------------------------------------------

/// Read the status file and render it as a tree. Returns `None` if PID 1 has
/// not produced a status file yet.
pub fn render(color: bool) -> Option<String> {
    let text = std::fs::read_to_string(STATUS_PATH).ok()?;
    Some(render_model(&parse(&text), color))
}

fn unit_token(s: UnitState, color: bool) -> &'static str {
    if color {
        match s {
            UnitState::Ok => "\x1b[1;32m[  OK  ]\x1b[0m",
            UnitState::Fail(_) | UnitState::Signal(_) => "\x1b[1;31m[ FAIL ]\x1b[0m",
            UnitState::Running => "\x1b[1;33m[  ..  ]\x1b[0m",
            UnitState::Pending => "\x1b[2m[ wait ]\x1b[0m",
        }
    } else {
        match s {
            UnitState::Ok => "[  OK  ]",
            UnitState::Fail(_) | UnitState::Signal(_) => "[ FAIL ]",
            UnitState::Running => "[  ..  ]",
            UnitState::Pending => "[ wait ]",
        }
    }
}

fn unit_suffix(s: UnitState) -> String {
    match s {
        UnitState::Fail(c) => format!("  (exit {c})"),
        UnitState::Signal(s) => format!("  (signal {s})"),
        _ => String::new(),
    }
}

fn daemon_token(s: DaemonState, color: bool) -> String {
    let (txt, c) = match s {
        DaemonState::Up => ("  up  ", "1;32"),
        DaemonState::Starting => ("start ", "1;36"),
        DaemonState::Down => (" down ", "1;31"),
        DaemonState::Stopped => (" stop ", "2"),
        DaemonState::CrashLoop => ("crash!", "1;31"),
    };
    if color {
        format!("\x1b[{c}m[{txt}]\x1b[0m")
    } else {
        format!("[{txt}]")
    }
}

fn render_model(m: &Model, color: bool) -> String {
    let mut o = String::new();

    // --- sequential ---
    o.push_str("sequential\n");
    if m.seq.is_empty() {
        o.push_str("  (none)\n");
    }
    for (i, u) in m.seq.iter().enumerate() {
        let branch = if i + 1 == m.seq.len() { "└─" } else { "├─" };
        let _ = writeln!(o, "  {branch} {} {}{}", unit_token(u.state, color), u.key, unit_suffix(u.state));
    }

    // --- groups ---
    o.push_str("groups\n");
    if m.groups.is_empty() {
        o.push_str("  (none)\n");
    }
    for (gi, g) in m.groups.iter().enumerate() {
        let glast = gi + 1 == m.groups.len();
        let gbranch = if glast { "└─" } else { "├─" };
        let gcont = if glast { "   " } else { "│  " };
        let _ = writeln!(o, "  {gbranch} {} ({})", g.name, if g.complete { "complete" } else { "running" });
        for (ui, u) in g.units.iter().enumerate() {
            let ubranch = if ui + 1 == g.units.len() { "└─" } else { "├─" };
            let _ = writeln!(o, "  {gcont}{ubranch} {} {}{}", unit_token(u.state, color), u.key, unit_suffix(u.state));
        }
    }

    // --- daemons ---
    o.push_str("daemons\n");
    if m.daemons.is_empty() {
        o.push_str("  (none)\n");
    }
    for (i, d) in m.daemons.iter().enumerate() {
        let branch = if i + 1 == m.daemons.len() { "└─" } else { "├─" };
        let pid = if d.pid > 0 { format!("pid {}", d.pid) } else { "—".to_string() };
        let _ = writeln!(
            o,
            "  {branch} {} {:<12} {:<8} restarts {}",
            daemon_token(d.state, color),
            d.name,
            pid,
            d.restarts
        );
    }

    o
}
