// SPDX-License-Identifier: GPL-2.0-or-later
// tinycron: a cron with a web UI. HTTP API (axum), SQLite store, scheduler and job runner, C plugins.
//
// One process: the web server and the runner are threads. Each run is a forked child. tokio removes a socket from
// epoll before closing it, and Rust opens every descriptor close-on-exec, so a job child only ever holds stdin,
// stdout, stderr (and fd 3 for plugins).
mod cron;

use rusqlite::{Connection, OptionalExtension, params};
use std::cell::RefCell;
use std::ffi::{CStr, CString, OsStr, OsString, c_char, c_int};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use axum::extract::{DefaultBodyLimit, Form, Path};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router, body::Bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

unsafe extern "C" {
    fn tzset(); // not in the libc crate
}

const OUT_CAP: usize = 64 * 1024; // per-run output kept in the DB; the rest is dropped
const KEEP_RUNS: i64 = 100; // runs kept per task
const COMMAND_MAX: usize = 4095;
const UPLOAD_MAX: usize = 4 * 1024 * 1024; // a plugin is a few tens of KB; this is only a sanity cap
const INDEX_HTML: &str = include_str!("../web/index.html");

static DB_PATH: OnceLock<String> = OnceLock::new();
static PLUGIN_DIRS: OnceLock<String> = OnceLock::new();
static WAKE: OnceLock<Sender<()>> = OnceLock::new(); // web -> runner: a run was queued

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn local_tm(t: i64) -> libc::tm {
    // SAFETY: localtime_r only writes the tm we own.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    }
}

fn access(path: &str, mode: c_int) -> bool {
    CString::new(path).is_ok_and(|p| unsafe { libc::access(p.as_ptr(), mode) } == 0)
}

// ---- plugins ----
// A plugin is <dir>/<name>.so, dir being one of the ':'-separated TINYCRON_PLUGINS directories (earlier ones win).
// A task command "@name args" runs tc_main(argc, argv) from it, "@name:job args" runs tc_job. Only the re-executed
// child (plugin_main) dlopen()s, so libcurl and friends never load into the server.

fn plugin_dirs() -> &'static str {
    PLUGIN_DIRS.get_or_init(|| match std::env::var("TINYCRON_PLUGINS") {
        Ok(e) if !e.is_empty() => e,
        _ => {
            let exe = fs::read_link("/proc/self/exe").unwrap_or_default();
            format!("{}/plugins", exe.parent().map_or(String::new(), |p| p.display().to_string()))
        }
    })
}

fn ident_ok(s: &str) -> bool {
    (1..=40).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn fn_ok(s: &str) -> bool {
    (1..=40).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Path of the plugin called name in the first directory that has it.
fn plugin_find(name: &str) -> Option<String> {
    if !ident_ok(name) {
        return None;
    }
    plugin_dirs().split(':').filter(|d| !d.is_empty()).map(|d| format!("{d}/{name}.so")).find(|p| access(p, libc::R_OK))
}

/// Why a "@name[:job]" task command cannot work, or None. The function itself is only checked when it runs.
fn plugin_spec_error(cmd: &str) -> Option<&'static str> {
    let spec = cmd[1..].split([' ', '\t']).next().unwrap_or("");
    if spec.len() >= 96 {
        return Some("plugin name too long");
    }
    let (name, func) = spec.split_once(':').unwrap_or((spec, "main"));
    if !fn_ok(func) {
        return Some("function names use A-Z a-z 0-9 _ (1 to 40 characters)");
    }
    plugin_find(name).is_none().then_some("no such plugin in the plugins directories")
}

/// Child side: tell the parent, on fd 3, which files this process mapped (the plugin and every library it pulled in),
/// so the parent can drop them from the page cache once we have exited (evict_cached).
extern "C" fn list_mapped_files() {
    let (Ok(maps), mut out) = (fs::read_to_string("/proc/self/maps"), unsafe { File::from_raw_fd(3) }) else { return };
    let mut last = "";
    for path in maps.lines().filter_map(|l| l.find('/').map(|i| &l[i..])) {
        if !path.ends_with(" (deleted)") && path != last {
            let _ = writeln!(out, "{path}");
            last = path;
        }
    }
}

fn plugin_main(args: &[OsString], evict: bool) -> c_int {
    let spec = args[0].to_string_lossy();
    let (name, func) = spec.split_once(':').unwrap_or((&spec, "main"));
    if !fn_ok(func) {
        eprintln!("ERROR: bad function name in {spec} (use A-Z a-z 0-9 _)");
        return 127;
    }
    let Some(so) = plugin_find(name) else {
        eprintln!("ERROR: plugin {name} not found in {}", plugin_dirs());
        return 127;
    };
    let so = CString::new(so).unwrap_or_default();
    // SAFETY: loading and calling the plugin is the point of this child process; the ABI is int tc_<job>(int, char **).
    unsafe {
        let h = libc::dlopen(so.as_ptr(), libc::RTLD_NOW);
        if h.is_null() {
            eprintln!("ERROR: cannot load plugin {name}: {}", CStr::from_ptr(libc::dlerror()).to_string_lossy());
            return 127;
        }
        let sym = CString::new(format!("tc_{func}")).unwrap_or_default();
        let f = libc::dlsym(h, sym.as_ptr());
        if f.is_null() {
            eprintln!("ERROR: plugin {name} has no function tc_{func}");
            return 127;
        }
        if evict {
            libc::atexit(list_mapped_files); // also runs when the plugin calls exit()
        }
        let f: extern "C" fn(c_int, *mut *mut c_char) -> c_int = std::mem::transmute(f);
        let owned: Vec<CString> = args.iter().map(|a| CString::new(a.as_bytes()).unwrap_or_default()).collect();
        let mut argv: Vec<*mut c_char> = owned.iter().map(|a| a.as_ptr() as *mut c_char).collect();
        argv.push(std::ptr::null_mut());
        f(owned.len() as c_int, argv.as_mut_ptr())
    }
}

// ---- database: one connection per thread ----

thread_local! {
    static DB: RefCell<Option<Connection>> = const { RefCell::new(None) };
}

/// Runs a statement and ignores whatever rows it returns (several PRAGMAs answer with one).
fn exec(c: &Connection, sql: &str) -> rusqlite::Result<()> {
    c.prepare(sql)?.query([])?.next().map(|_| ())
}

fn db<T>(f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    DB.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let path = DB_PATH.get().map_or("tinycron.db", String::as_str);
            let c = Connection::open(path).unwrap_or_else(|e| panic!("cannot open {path}: {e}"));
            c.busy_timeout(Duration::from_secs(5))?;
            // The default write-ahead log grows to 4 MB and the kernel caches all of it: checkpoint every 64 pages
            // and truncate the log.
            for p in ["PRAGMA wal_autocheckpoint=64", "PRAGMA journal_size_limit=262144", "PRAGMA cache_size=-512"] {
                exec(&c, p)?;
            }
            *slot = Some(c);
        }
        f(slot.as_ref().expect("opened above"))
    })
}

// ---- runner ----

struct Job {
    run_id: i64,
    task_id: i64,
    timeout_s: i64,
    command: String,
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe2 just returned these two descriptors and nothing else owns them.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Parent side: drop the files a finished plugin run listed from the page cache. Pages that are still mapped, like
/// the ones this server uses, are skipped by the kernel, so only the plugin's libraries go.
fn evict_cached(fd: OwnedFd) {
    unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) }; // a plugin that forked could still hold the write end
    let mut list = Vec::new();
    let _ = File::from(fd).take(32767).read_to_end(&mut list);
    for path in String::from_utf8_lossy(&list).lines() {
        let Ok(f) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path) else { continue };
        if f.metadata().is_ok_and(|m| m.is_file()) {
            unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        }
    }
}

/// Starts the job's child and collects its output until it exits or times out. Returns the exit code.
fn run_child(j: &Job, t0: Instant, out: &mut Vec<u8>, timed_out: &mut bool) -> std::io::Result<i32> {
    let (r, w) = pipe()?;
    let mut ev = None;
    let mut cmd = match j.command.strip_prefix('@') {
        Some(spec) => {
            let mut c = Command::new("/proc/self/exe");
            c.arg0("tinycron");
            if let Ok((er, ew)) = pipe() {
                let fd = ew.as_raw_fd();
                // fd 3 is the list of mapped files for evict_cached(); without the pipe the plugin just runs.
                // SAFETY: only async-signal-safe calls between fork and exec.
                unsafe {
                    c.pre_exec(move || {
                        let rc = if fd == 3 { libc::fcntl(3, libc::F_SETFD, 0) } else { libc::dup2(fd, 3) };
                        if rc < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
                    })
                };
                c.arg("--plugin-evict");
                ev = Some((er, ew));
            } else {
                c.arg("--plugin");
            }
            c.args(spec.split([' ', '\t']).filter(|t| !t.is_empty()).take(17));
            c
        }
        None => {
            let mut c = Command::new("/bin/sh");
            c.arg0("sh").arg("-c").arg(&j.command);
            c
        }
    };
    cmd.stdin(Stdio::null()).stdout(Stdio::from(w.try_clone()?)).stderr(Stdio::from(w)).process_group(0);
    let mut child = cmd.spawn()?;
    drop(cmd); // closes our copies of the write ends, so the pipe reaches EOF when the job exits
    let ev = ev.map(|(er, _ew)| er);

    let mut f = File::from(r);
    let deadline = t0 + Duration::from_secs(j.timeout_s as u64);
    let mut buf = [0u8; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            *timed_out = true;
            break;
        }
        let mut p = libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, left.as_millis().clamp(1, 60_000) as c_int) } <= 0 {
            continue;
        }
        match f.read(&mut buf) {
            Ok(0) | Err(_) => break, // EOF: every writer closed the pipe
            Ok(n) => out.extend_from_slice(&buf[..n.min(OUT_CAP - out.len())]),
        }
    }
    if *timed_out {
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    }
    drop(f);
    let st = child.wait()?;
    if let Some(er) = ev {
        evict_cached(er);
    }
    Ok(st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0)))
}

fn job_main(j: Job) {
    let t0 = Instant::now();
    let (mut out, mut timed_out) = (Vec::new(), false);
    let code = run_child(&j, t0, &mut out, &mut timed_out).unwrap_or_else(|e| {
        eprintln!("run {}: cannot start: {e}", j.run_id);
        -1
    });
    let status = if timed_out { "timeout" } else if code == 0 { "ok" } else { "failed" };
    let ms = t0.elapsed().as_millis() as i64;
    let saved = db(|c| {
        c.execute(
            "UPDATE runs SET duration_ms=?,exit_code=?,status=?,output=? WHERE id=?",
            params![ms, code, status, String::from_utf8_lossy(&out), j.run_id],
        )?;
        c.execute(
            "DELETE FROM runs WHERE task_id=?1 AND id NOT IN (SELECT id FROM runs WHERE task_id=?1 ORDER BY id DESC LIMIT ?2)",
            params![j.task_id, KEEP_RUNS],
        )
    });
    if let Err(e) = saved {
        eprintln!("run {}: cannot save the result: {e}", j.run_id);
    }
}

/// Queues a run. Returns the run id, 0 if the task already has a queued or running run, -1 if there is no such task.
fn queue_run(task_id: i64) -> rusqlite::Result<i64> {
    db(|c| {
        let n = c.execute(
            "INSERT INTO runs(task_id,started_at,status,command) SELECT id,?2,'queued',command FROM tasks WHERE id=?1 \
             AND NOT EXISTS (SELECT 1 FROM runs WHERE task_id=?1 AND status IN ('queued','running'))",
            params![task_id, now()],
        )?;
        if n > 0 {
            let rid = c.last_insert_rowid();
            if let Some(w) = WAKE.get() {
                let _ = w.send(());
            }
            return Ok(rid);
        }
        let exists = c.query_row("SELECT 1 FROM tasks WHERE id=?", [task_id], |_| Ok(())).optional()?;
        Ok(if exists.is_some() { 0 } else { -1 })
    })
}

/// Runner: turn queued runs into running ones, one job thread each. Returns how many it picked up.
fn dispatch_queued() -> rusqlite::Result<usize> {
    let jobs = db(|c| {
        c.prepare(
            "SELECT r.id,r.task_id,COALESCE(r.command,t.command),t.timeout_s FROM runs r JOIN tasks t ON t.id=r.task_id \
             WHERE r.status='queued' ORDER BY r.id LIMIT 64",
        )?
        .query_map([], |r| Ok(Job { run_id: r.get(0)?, task_id: r.get(1)?, command: r.get(2)?, timeout_s: r.get(3)? }))?
        .collect::<rusqlite::Result<Vec<_>>>()
    })?;
    let n = jobs.len();
    for j in jobs {
        let started =
            db(|c| c.execute("UPDATE runs SET status='running',started_at=? WHERE id=? AND status='queued'", params![now(), j.run_id]))?;
        if started == 0 {
            continue; // the task was deleted meanwhile
        }
        let id = j.run_id;
        if let Err(e) = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || job_main(j)) {
            eprintln!("run {id}: cannot start a thread: {e}");
            db(|c| c.execute("UPDATE runs SET status='failed' WHERE id=?", [id]))?;
        }
    }
    Ok(n)
}

/// Runner: queue a run of every enabled task whose schedule matches this minute.
fn schedule_minute(t: i64) -> rusqlite::Result<()> {
    let tm = local_tm(t);
    let (mi, h, d, mo, wd) = (tm.tm_min as u32, tm.tm_hour as u32, tm.tm_mday as u32, tm.tm_mon as u32 + 1, tm.tm_wday as u32);
    let due: Vec<i64> = db(|c| {
        let mut s = c.prepare("SELECT id,cron FROM tasks WHERE enabled=1")?;
        let rows = s.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut due = Vec::new();
        for row in rows {
            let (id, expr) = row?;
            if cron::parse(&expr).is_some_and(|c| c.matches(mi, h, d, mo, wd)) {
                due.push(id);
            }
        }
        Ok(due)
    })?;
    for id in due {
        queue_run(id)?;
    }
    Ok(())
}

fn runner(wake: Receiver<()>) {
    let mut minute = now() / 60;
    loop {
        loop {
            match dispatch_queued() {
                Ok(0) => break,
                Ok(_) => {} // a batch is capped, so go on until the queue is empty
                Err(e) => {
                    eprintln!("runner: {e}");
                    break;
                }
            }
        }
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() % 60_000) as u64;
        let _ = wake.recv_timeout(Duration::from_millis(60_000 - ms)); // to the next minute boundary, or a queued run
        while wake.try_recv().is_ok() {} // one dispatch pass serves every queued run
        let t = now();
        if t / 60 != minute {
            minute = t / 60;
            if let Err(e) = schedule_minute(t) {
                eprintln!("scheduler: {e}");
            }
        }
    }
}

/// Docker secrets show up as files in /run/secrets/<name>. Expose each as the environment variable <name>, so tasks
/// and plugins read them like any other variable. A variable that is already set wins. Only names are logged.
/// Must run before any thread starts (set_var).
fn load_secrets() {
    let dir = std::env::var("TINYCRON_SECRETS").unwrap_or_else(|_| "/run/secrets".into());
    let Ok(entries) = fs::read_dir(&dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let n = name.as_bytes();
        let valid = n.first().is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
            && n.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_');
        if !valid || std::env::var_os(&name).is_some() {
            continue;
        }
        let f = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(e.path());
        let Ok(f) = f else { continue };
        let mut val = Vec::new();
        if !f.metadata().is_ok_and(|m| m.is_file()) || f.take(16384).read_to_end(&mut val).is_err() || val.len() == 16384 {
            eprintln!("secret {}: unreadable or larger than 16383 bytes, skipped", name.to_string_lossy());
            continue;
        }
        while val.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
            val.pop(); // editors and `echo` add a final newline
        }
        if !val.contains(&0) {
            // SAFETY: called from main() before any other thread exists.
            unsafe { std::env::set_var(&name, OsStr::from_bytes(&val)) };
            eprintln!("secret {} loaded", name.to_string_lossy());
        }
    }
}

// ---- HTTP API (form-encoded in, JSON out) ----

/// An API error: the status and {"error": msg}, which the UI shows as is.
struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        eprintln!("sql: {e}");
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, "database error")
    }
}

type ApiResult<T = Json<Value>> = Result<T, ApiError>;

fn bad(msg: &'static str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg)
}

/// A positive id from the path, parsed by hand so a bad one gets the usual JSON error and not axum's plain text.
fn parse_id(s: &str, msg: &'static str) -> Result<i64, ApiError> {
    s.parse::<i64>().ok().filter(|id| *id > 0).ok_or(bad(msg))
}

#[derive(Serialize)]
struct Task {
    id: i64,
    name: String,
    cron: String,
    command: String,
    timeout_s: i64,
    enabled: i64,
    last_status: String,
    last_run: i64,
}

#[derive(Serialize)]
struct RunSummary {
    id: i64,
    started_at: i64,
    duration_ms: i64,
    exit_code: i64,
    status: String,
}

#[derive(Serialize)]
struct Run {
    id: i64,
    task_id: i64,
    started_at: i64,
    duration_ms: i64,
    exit_code: i64,
    status: String,
    output: String,
    command: Option<String>, // null for runs recorded before commands were saved
}

#[derive(Deserialize)]
struct TaskForm {
    name: Option<String>,
    cron: Option<String>,
    command: Option<String>,
    timeout_s: Option<String>,
    enabled: Option<String>,
}

async fn list_tasks() -> ApiResult<Json<Vec<Task>>> {
    let tasks = db(|c| {
        c.prepare(
            "SELECT t.id,t.name,t.cron,t.command,t.timeout_s,t.enabled,\
             (SELECT status FROM runs WHERE task_id=t.id ORDER BY id DESC LIMIT 1),\
             (SELECT started_at FROM runs WHERE task_id=t.id ORDER BY id DESC LIMIT 1) FROM tasks t ORDER BY t.id",
        )?
        .query_map([], |r| {
            Ok(Task {
                id: r.get(0)?,
                name: r.get(1)?,
                cron: r.get(2)?,
                command: r.get(3)?,
                timeout_s: r.get(4)?,
                enabled: r.get(5)?,
                last_status: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                last_run: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
            })
        })?
        .collect()
    })?;
    Ok(Json(tasks))
}

fn save_task(id: i64, f: TaskForm) -> ApiResult {
    let (name, cr, cmd) = (f.name.unwrap_or_default(), f.cron.unwrap_or_default(), f.command.unwrap_or_default());
    if name.is_empty() || name.len() > 200 {
        return Err(bad("name is required (max 200 chars)"));
    }
    if cron::parse(&cr).is_none() {
        return Err(bad("cron must be 5 fields: minute hour day-of-month month day-of-week"));
    }
    if cmd.is_empty() || cmd.len() > COMMAND_MAX {
        return Err(bad("command is required (max 4095 chars)"));
    }
    if let Some(why) = cmd.starts_with('@').then(|| plugin_spec_error(&cmd)).flatten() {
        return Err(bad(why));
    }
    let timeout = f.timeout_s.map_or(3600, |t| t.trim().parse::<i64>().unwrap_or(0));
    if !(1..=86400).contains(&timeout) {
        return Err(bad("timeout_s must be between 1 and 86400"));
    }
    let enabled = f.enabled.is_some_and(|e| e.starts_with('1'));
    let id = db(|c| {
        if id == 0 {
            c.execute("INSERT INTO tasks(name,cron,command,timeout_s,enabled) VALUES(?,?,?,?,?)", params![name, cr, cmd, timeout, enabled])?;
            return Ok(c.last_insert_rowid());
        }
        let n = c.execute("UPDATE tasks SET name=?,cron=?,command=?,timeout_s=?,enabled=? WHERE id=?", params![name, cr, cmd, timeout, enabled, id])?;
        Ok(if n == 0 { 0 } else { id })
    })?;
    if id == 0 {
        return Err(ApiError(StatusCode::NOT_FOUND, "no such task"));
    }
    Ok(Json(json!({ "id": id })))
}

async fn create_task(Form(f): Form<TaskForm>) -> ApiResult {
    save_task(0, f)
}

async fn update_task(Path(id): Path<String>, Form(f): Form<TaskForm>) -> ApiResult {
    save_task(parse_id(&id, "bad task id")?, f)
}

async fn delete_task(Path(id): Path<String>) -> ApiResult {
    let id = parse_id(&id, "bad task id")?;
    db(|c| {
        c.execute("DELETE FROM runs WHERE task_id=?", [id])?;
        c.execute("DELETE FROM tasks WHERE id=?", [id])
    })?;
    Ok(Json(json!({ "ok": true })))
}

async fn run_task(Path(id): Path<String>) -> ApiResult {
    match queue_run(parse_id(&id, "bad task id")?)? {
        -1 => Err(ApiError(StatusCode::NOT_FOUND, "no such task")),
        0 => Err(bad("task is already queued or running")),
        run => Ok(Json(json!({ "run_id": run }))),
    }
}

async fn list_runs(Path(id): Path<String>) -> ApiResult<Json<Vec<RunSummary>>> {
    let id = parse_id(&id, "bad task id")?;
    let runs = db(|c| {
        c.prepare("SELECT id,started_at,duration_ms,exit_code,status FROM runs WHERE task_id=? ORDER BY id DESC LIMIT 50")?
            .query_map([id], |r| {
                Ok(RunSummary {
                    id: r.get(0)?,
                    started_at: r.get(1)?,
                    duration_ms: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    exit_code: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    status: r.get(4)?,
                })
            })?
            .collect()
    })?;
    Ok(Json(runs))
}

async fn get_run(Path(id): Path<String>) -> ApiResult<Json<Run>> {
    let id = parse_id(&id, "bad run id")?;
    let run = db(|c| {
        c.query_row("SELECT id,task_id,started_at,duration_ms,exit_code,status,output,command FROM runs WHERE id=?", [id], |r| {
            Ok(Run {
                id: r.get(0)?,
                task_id: r.get(1)?,
                started_at: r.get(2)?,
                duration_ms: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                exit_code: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                status: r.get(5)?,
                output: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                command: r.get(7)?,
            })
        })
        .optional()
    })?;
    run.map(Json).ok_or(ApiError(StatusCode::NOT_FOUND, "no such run"))
}

/// Uploads go to the last directory of TINYCRON_PLUGINS: in the image that is /plugins (a volume), while the
/// shipped plugins sit in an earlier, read-only one.
fn last_plugin_dir() -> Option<&'static str> {
    plugin_dirs().rsplit(':').next().filter(|d| !d.is_empty())
}

/// Sorted plugin names (file names minus ".so") in dir.
fn so_names(dir: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".so").filter(|b| ident_ok(b)).map(String::from))
        .collect();
    names.sort();
    names
}

async fn plugins() -> Json<Value> {
    let mut available = Vec::new();
    for d in plugin_dirs().split(':').filter(|d| !d.is_empty()) {
        // listed once, from the first directory that has it (the one a run would load)
        available.extend(so_names(d).into_iter().filter(|n| plugin_find(n).is_some_and(|hit| hit == format!("{d}/{n}.so"))));
    }
    // Uploaded plugins live in the last directory: those can be removed, and it decides whether uploading works.
    let up = last_plugin_dir().filter(|d| access(d, libc::W_OK | libc::X_OK));
    Json(json!({ "available": available, "removable": up.map(so_names).unwrap_or_default(), "upload": up.is_some() }))
}

/// A 64-bit little-endian ELF shared object built for this CPU: enough to refuse text files and other junk. The real
/// test, loading it, only happens in the child that runs a task (the server never dlopen()s).
fn elf_shared_object_ok(b: &[u8]) -> bool {
    const MACHINE: u16 = if cfg!(target_arch = "x86_64") { 62 } else if cfg!(target_arch = "aarch64") { 183 } else { 0 };
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return false;
    }
    let (kind, machine) = (u16::from_le_bytes([b[16], b[17]]), u16::from_le_bytes([b[18], b[19]]));
    kind == 3 && (MACHINE == 0 || machine == MACHINE)
}

async fn upload_plugin(Path(name): Path<String>, body: Bytes) -> ApiResult {
    if !ident_ok(&name) {
        return Err(bad("plugin names use A-Z a-z 0-9 _ - (1 to 40 characters)"));
    }
    if body.is_empty() {
        return Err(bad("send the .so file as the request body"));
    }
    if body.len() > UPLOAD_MAX {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "the plugin is larger than 4 MB"));
    }
    if !elf_shared_object_ok(&body) {
        return Err(bad("not a 64-bit ELF shared object (.so) for this machine"));
    }
    let Some(dir) = last_plugin_dir().filter(|d| access(d, libc::W_OK | libc::X_OK)) else {
        return Err(ApiError(StatusCode::FORBIDDEN, "no writable plugins directory (the last entry of TINYCRON_PLUGINS)"));
    };
    let dst = format!("{dir}/{name}.so");
    if plugin_find(&name).is_some_and(|other| other != dst) {
        return Err(bad("a plugin with that name ships with tinycron and cannot be replaced"));
    }
    // Written beside the target and renamed, so a task never loads a half-written file, and a run that has the old
    // file mapped keeps its own copy.
    let tmp = format!("{dir}/.upload-{}", SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    let written = OpenOptions::new().write(true).create_new(true).open(&tmp).and_then(|mut f| {
        f.write_all(&body)?;
        f.set_permissions(fs::Permissions::from_mode(0o755))?;
        f.sync_all()
    });
    if written.and_then(|_| fs::rename(&tmp, &dst)).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, "cannot write the plugin file"));
    }
    Ok(Json(json!({ "ok": true, "name": name, "size": body.len() })))
}

async fn delete_plugin(Path(name): Path<String>) -> ApiResult {
    if !ident_ok(&name) {
        return Err(bad("bad plugin name"));
    }
    let Some(dir) = last_plugin_dir() else { return Err(ApiError(StatusCode::NOT_FOUND, "not an uploaded plugin")) };
    match fs::remove_file(format!("{dir}/{name}.so")) {
        Ok(()) => Ok(Json(json!({ "ok": true }))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ApiError(StatusCode::NOT_FOUND, "not an uploaded plugin, or not removable")),
        Err(_) => Err(ApiError(StatusCode::FORBIDDEN, "not an uploaded plugin, or not removable")),
    }
}

/// Lets the UI compute "next run" in the server's zone.
async fn info() -> Json<Value> {
    let tm = local_tm(now());
    let tz = if tm.tm_zone.is_null() { String::new() } else { unsafe { CStr::from_ptr(tm.tm_zone) }.to_string_lossy().into() };
    Json(json!({ "tz": tz, "utc_offset_s": tm.tm_gmtoff }))
}

/// No login: access control is the network. This header is the CSRF guard: a web page can send a form POST
/// cross-origin, but not one carrying a custom header. shortcut: does not stop DNS rebinding, put the service behind a
/// fixed name if that matters.
async fn require_header(rq: axum::extract::Request, next: Next) -> axum::response::Response {
    if rq.headers().get("x-requested-with").is_some_and(|v| v == "tinycron") {
        next.run(rq).await
    } else {
        ApiError(StatusCode::UNAUTHORIZED, "missing X-Requested-With header").into_response()
    }
}

fn app() -> Router {
    let api = Router::new()
        .route("/tasks", get(list_tasks).post(create_task))
        .route("/tasks/{id}/runs", get(list_runs))
        .route("/tasks/{id}/update", post(update_task))
        .route("/tasks/{id}/delete", post(delete_task))
        .route("/tasks/{id}/run", post(run_task))
        .route("/runs/{id}", get(get_run))
        .route("/plugins", get(plugins))
        .route("/plugins/{name}", post(upload_plugin))
        .route("/plugins/{name}/delete", post(delete_plugin))
        .route("/info", get(info))
        .fallback(|| async { ApiError(StatusCode::NOT_FOUND, "unknown endpoint") })
        .layer(middleware::from_fn(require_header))
        // one byte over the cap, so upload_plugin can tell "too large" apart (axum would answer 413 in plain text)
        .layer(DefaultBodyLimit::max(UPLOAD_MAX + 1));
    Router::new().route("/", get(|| async { Html(INDEX_HTML) })).nest("/api", api)
}

extern "C" fn on_sigterm(_: c_int) {
    // As PID 1 in a container we would otherwise ignore SIGTERM, and `docker stop` waits 10 s. SQLite is crash-safe.
    unsafe { libc::_exit(0) };
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if args.len() >= 3 && (args[1] == "--plugin" || args[1] == "--plugin-evict") {
        // child of a "@name" task; exit() runs the atexit list and flushes the plugin's stdio
        std::process::exit(plugin_main(&args[2..], args[1] == "--plugin-evict"));
    }
    plugin_dirs();
    load_secrets();
    unsafe { tzset() };
    let _ = DB_PATH.set(std::env::var("TINYCRON_DB").unwrap_or_else(|_| "tinycron.db".into()));

    let schema = db(|c| {
        exec(c, "PRAGMA journal_mode=WAL")?;
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks(id INTEGER PRIMARY KEY, name TEXT NOT NULL, cron TEXT NOT NULL,
              command TEXT NOT NULL, timeout_s INTEGER NOT NULL DEFAULT 3600, enabled INTEGER NOT NULL DEFAULT 1);
             CREATE TABLE IF NOT EXISTS runs(id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL, started_at INTEGER NOT NULL,
              duration_ms INTEGER, exit_code INTEGER, status TEXT NOT NULL, output TEXT, command TEXT);
             CREATE INDEX IF NOT EXISTS runs_task ON runs(task_id,id);
             UPDATE runs SET status='aborted' WHERE status IN ('running','queued');",
        )?;
        // Databases from before runs recorded their command get the column; older runs simply have none.
        if c.prepare("SELECT command FROM runs LIMIT 0").is_err() {
            c.execute_batch("ALTER TABLE runs ADD COLUMN command TEXT")?;
        }
        Ok(())
    });
    if let Err(e) = schema {
        eprintln!("schema: {e}");
        std::process::exit(1);
    }

    unsafe { libc::signal(libc::SIGTERM, on_sigterm as extern "C" fn(c_int) as libc::sighandler_t) };
    let (tx, rx) = mpsc::channel();
    let _ = WAKE.set(tx);
    // panic = "abort" in Cargo.toml: if the runner dies the whole process exits and Docker restarts it.
    std::thread::Builder::new().name("runner".into()).stack_size(256 * 1024).spawn(move || runner(rx)).expect("runner thread");

    // One runtime thread keeps the footprint small. shortcut: handlers call SQLite directly, so a request waiting on
    // a locked database (busy_timeout, 5 s) holds up the others; move them to spawn_blocking if that ever shows.
    let rt = tokio::runtime::Builder::new_current_thread().enable_io().build().expect("tokio runtime");
    let listen = std::env::var("TINYCRON_LISTEN").unwrap_or_else(|_| "127.0.0.1:7172".into());
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind(&listen).await.unwrap_or_else(|e| {
            eprintln!("cannot listen on {listen}: {e}");
            std::process::exit(1);
        });
        axum::serve(listener, app()).await.expect("server");
    });
}
