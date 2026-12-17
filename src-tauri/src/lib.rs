use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use tauri::Manager;

const SIDECAR_PORT: u16 = 8765;

/// Keeps the sidecar process alive for the lifetime of the app, and gives the
/// exit handler something to terminate. Dropping a std Child does not stop the
/// process, so it is NOT cleaned up automatically — see the RunEvent::Exit
/// handler at the bottom of run().
///
/// `exiting` closes the race with the background spawn thread: if the app
/// quits before the sidecar has been spawned, that thread terminates the
/// child itself instead of parking it here after the exit handler has run.
#[derive(Default)]
struct SidecarState {
    child: Option<Child>,
    exiting: bool,
}
#[derive(Clone, Default)]
struct SidecarChild(Arc<Mutex<SidecarState>>);

fn sigterm(pid: u32) {
    let _ = Command::new("/bin/kill")
        .args(["-TERM", &pid.to_string()])
        .status();
}

fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Reclaim the sidecar port from a stale taskos-server (P17).
/// A force-quit, crash, or plain SIGTERM to the UI never reaches the
/// RunEvent::Exit handler, so the old sidecar survives holding the port — and
/// this instance's sidecar would fail to bind, leaving the window talking to a
/// stale backend. Only processes whose command line is a taskos-server binary
/// are touched. A free port (the normal case) skips lsof entirely; after a
/// reclaim we wait only until the port is actually released (max 2 s),
/// instead of a fixed sleep on every launch.
fn reclaim_sidecar_port(port: u16) {
    if port_is_free(port) {
        return;
    }
    let mut reclaimed = false;
    if let Ok(out) = Command::new("/usr/sbin/lsof")
        .args(["-ti", &format!("tcp:{port}")])
        .output()
    {
        for pid in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            let cmd = Command::new("/bin/ps")
                .args(["-o", "command=", "-p", pid])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default();
            if cmd.contains("taskos-server") {
                eprintln!("[taskos] reclaiming port {port} from stale sidecar (pid {pid})");
                let _ = Command::new("/bin/kill").args(["-TERM", pid]).status();
                reclaimed = true;
            }
        }
    }
    if reclaimed {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !port_is_free(port) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// Canonical local database (P17 §4): ~/.taskmanager/taskos.db — the same
/// path the dev backend documents, so the packaged app and development share
/// exactly one dataset and the "old app vs new app" split cannot recur.
/// Pre-P17 packaged builds stored the DB in the platform app-data dir
/// (`legacy_dir`); if the canonical file does not exist yet but that legacy DB
/// does, adopt it by copying the DB plus its WAL/SHM companions (safe: this
/// app has not opened it yet). When both exist, the canonical file wins and
/// the legacy copy is left untouched.
/// Test override: an explicit TASKOS_DB_PATH in the app's own launch
/// environment wins (e.g. pointing a test build at a copy of the database).
/// Normal launches don't set it and use the canonical path.
fn resolve_db_path(legacy_dir: Option<PathBuf>) -> Result<PathBuf, String> {
    let db_override = std::env::var_os("TASKOS_DB_PATH")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    if let Some(path) = db_override {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        }
        eprintln!("[taskos] TASKOS_DB_PATH override in effect");
        return Ok(path);
    }
    match std::env::var("HOME") {
        Ok(home) => {
            let canonical_dir = PathBuf::from(&home).join(".taskmanager");
            std::fs::create_dir_all(&canonical_dir)
                .map_err(|e| format!("could not create {}: {e}", canonical_dir.display()))?;
            let canonical = canonical_dir.join("taskos.db");
            if !canonical.exists() {
                if let Some(legacy_dir) = legacy_dir {
                    if legacy_dir.join("taskos.db").exists() {
                        for ext in ["", "-wal", "-shm"] {
                            let src = legacy_dir.join(format!("taskos.db{ext}"));
                            if src.exists() {
                                let dst = canonical_dir.join(format!("taskos.db{ext}"));
                                if let Err(e) = std::fs::copy(&src, &dst) {
                                    eprintln!("[taskos] legacy DB copy failed ({}): {e}", src.display());
                                }
                            }
                        }
                        eprintln!("[taskos] adopted legacy database from {}", legacy_dir.display());
                    }
                }
            }
            Ok(canonical)
        }
        // No HOME (never the case on macOS) — keep the old app-data behavior
        // rather than failing to launch.
        Err(_) => {
            let dir = legacy_dir.ok_or("could not resolve app data directory")?;
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("could not create app data directory: {e}"))?;
            Ok(dir.join("taskos.db"))
        }
    }
}

/// Forward one sidecar output stream to the app's stderr, line by line.
///
/// This is required for two reasons:
///   1. Observability: sidecar log lines (uvicorn startup, errors, tracebacks)
///      appear in the Tauri app's stderr and are visible via `open … 2>log`
///      or Console.app during debugging.
///   2. Pipe health: if nobody reads the pipe it fills, and the sidecar's
///      writes to stdout/stderr block under back-pressure, which can hang
///      uvicorn's startup logging before it reaches accept() on the port.
fn drain(stream: impl Read + Send + 'static, state: SidecarChild, report_exit: bool) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        while matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            eprintln!("[sidecar] {}", String::from_utf8_lossy(&line).trim_end());
            line.clear();
        }
        if report_exit {
            // EOF: the sidecar closed its output, normally because it exited.
            let status = state
                .0
                .lock()
                .ok()
                .and_then(|mut s| s.child.as_mut().and_then(|c| c.try_wait().ok().flatten()));
            eprintln!("[sidecar] output closed — exit status: {status:?}");
        }
    });
}

/// Reclaim the port, spawn the sidecar, and park the child in `state`.
fn start_sidecar(sidecar: &Path, db_path: &Path, state: SidecarChild) {
    reclaim_sidecar_port(SIDECAR_PORT);

    let spawned = Command::new(sidecar)
        .env("TASKOS_DB_PATH", db_path)
        .env("TASKOS_PORT", SIDECAR_PORT.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            eprintln!("[taskos] failed to spawn taskos-server sidecar: {e}");
            return;
        }
    };
    let pid = child.id();
    eprintln!("[taskos] sidecar spawned (pid {pid})");
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    {
        // Store child so it stays alive until the app exits — unless the app
        // is already exiting, in which case stop it now.
        let mut guard = state.0.lock().unwrap();
        if guard.exiting {
            sigterm(pid);
            return;
        }
        guard.child = Some(child);
    }
    if let Some(out) = stdout {
        drain(out, state.clone(), true);
    }
    if let Some(err) = stderr {
        drain(err, state, false);
    }
}

pub fn run() {
    let context = tauri::generate_context!();

    // Start the Python/FastAPI sidecar before building the Tauri app (perf
    // pass). Builder setup — plugins, NSApplication, the window and its
    // webview — takes ~150 ms before the setup hook runs; spawning here lets
    // the sidecar boot in parallel with all of it instead of after it. The
    // frontend's boot gate polls /health, so nothing waits on the sidecar.
    //
    // The sidecar is a PyInstaller onedir tree bundled as a resource
    // (Contents/Resources/sidecar/), not an externalBin: a onefile binary
    // re-extracts and gets re-scanned by macOS on every launch (~6 s). See
    // scripts/build-sidecar.sh. Paths use Tauri's own resolution rules
    // (resource_dir; app_data_dir = data dir + bundle identifier).
    let sidecar = SidecarChild::default();
    let legacy_dir = dirs::data_dir().map(|d| d.join(&context.config().identifier));
    let sidecar_path = tauri::utils::platform::resource_dir(context.package_info(), &tauri::Env::default())
        .map(|dir| dir.join("sidecar").join("taskos-server"))
        .map_err(|e| format!("could not resolve resource directory: {e}"));
    // Errors are reported from the setup hook, which fails the launch exactly
    // as before.
    let startup: Result<(), String> = resolve_db_path(legacy_dir).and_then(|db_path| {
        eprintln!("[taskos] db_path = {}", db_path.display());
        let sidecar_path = sidecar_path?;
        if !sidecar_path.is_file() {
            return Err(format!(
                "taskos-server sidecar not found at {} — run scripts/build-sidecar.sh first",
                sidecar_path.display()
            ));
        }
        let state = sidecar.clone();
        std::thread::spawn(move || start_sidecar(&sidecar_path, &db_path, state));
        Ok(())
    });

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        // External safe-link opening (P10.0) — the webview intercepts clicks on
        // validated http/https/mailto links and opens them in the system
        // browser / mail client. Scope is restricted in capabilities/default.json.
        .plugin(tauri_plugin_opener::init())
        .manage(sidecar)
        .setup(move |_app| startup.map_err(Into::into))
        .build(context)
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // Terminate the sidecar when the app quits.
            //
            // Without this the sidecar outlives the app: dropping the Child
            // never stops it — on quit it is reparented to launchd and keeps
            // port 8765 bound. The next launch's sidecar then fails to bind and
            // exits, leaving the new window talking to the stale backend.
            //
            // SIGTERM, not Child::kill(): SIGKILL gives uvicorn no chance to
            // shut down cleanly (close SQLite connections, release the port).
            // With the onedir sidecar the PyInstaller bootloader and the Python
            // interpreter are one process, so SIGTERM reaches uvicorn directly.
            if let tauri::RunEvent::Exit = event {
                let state = app_handle.state::<SidecarChild>();
                let child = {
                    let mut guard = state.0.lock().unwrap();
                    guard.exiting = true;
                    guard.child.take()
                };
                if let Some(child) = child {
                    let pid = child.id();
                    sigterm(pid);
                    eprintln!("[taskos] sent SIGTERM to sidecar (pid {pid}) on exit");
                }
            }
        });
}
