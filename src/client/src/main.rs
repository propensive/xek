use std::env;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod acceptance;
mod bintel;
mod config;
mod daemon;
mod deadline;
mod descriptors;
mod session;
mod settings;
mod state;
mod java;
mod java_options;
mod launch;
mod progress;
mod protocol;
mod signals;
mod signing;
mod tty;
mod uds;
mod update;
mod verify;
mod wrapper;
mod xek;

// Debug-trace helper: when `XEK_DEBUG_LOG=1` (or `<TOOL>_DEBUG_LOG=1`) is set, writes a
// timestamped line to stderr from the launcher. Intentionally lazy — avoids any cost
// when the variable isn't set.
#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => {{
        if $crate::settings::tracing() {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            eprintln!("[eth +{ms}] {}", format!($($arg)*));
        }
    }};
}

use protocol::ClientInfo;
use uds::UnixStream;

const TERMINATION_POLL: Duration = Duration::from_millis(50);
// After a termination signal, how long the session is given to end — the invocation's
// stderr to drain and its exit status to arrive — before the launcher gives up on it and
// dies. This bounds only an invocation that accepted the signal and then failed to act on it.
const TERMINATION_GRACE: Duration = Duration::from_secs(2);
const STARTUP_FAILURE_EXIT_CODE: i32 = 2;

// The launcher re-invokes itself with this variable set when starting the daemon, so the
// JVM runs as a child of a process whose name matches the client (this binary *is* the
// renamed launcher). A variable rather than an argument sentinel, so that no argument value
// is reserved: the application may receive any argv at all.
pub const WRAP_VARIABLE: &str = "XEK_WRAP_JAVA";

// Argument values the daemon side reserves for its own internal invocations (shell
// completion and administration). They are the daemon's contract, not the launcher's; the
// launcher only recognises them so as not to touch the terminal for an invocation that runs
// behind the user's shell. See `spec/launcher.md`.
const INTERNAL_SENTINELS: [&str; 2] = ["{completions}", "{admin}"];
// The one of them a shell runs while the user waits at the prompt, and which is therefore given
// a deadline (`deadline.rs`).
const COMPLETIONS_SENTINEL: &str = "{completions}";

fn main() {
    // When this invocation began, so that a daemon it could not reach is reported with how long
    // the launcher spent trying.
    let started = Instant::now();
    let raw: Vec<OsString> = env::args_os().collect();
    debug!("main: argv={:?}", raw);
    if env::var_os(WRAP_VARIABLE).is_some() {
        debug!("main: dispatching to wrapper");
        wrapper::run(&raw[1..]);
    }

    let argv0: Option<OsString> = raw.first().cloned();
    let invoked_as = raw.first().map(|arg| arg.to_string_lossy().into_owned());
    let (script, args) = parse_arguments(raw);
    // Asks the launcher to download a JVM when none suitable is found; see `settings.rs`.
    let download = settings::on(settings::INSTALL_JAVA);
    let name = script.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    debug!("main: script={} name={} args={:?}", script.display(), name, args);

    // Internal invocations (completions, admin) must not touch the TTY, fork a
    // stdin-forwarding thread, or install signal handlers — doing so can steal input from
    // the parent shell or trigger SIGTTOU when the process runs in a background process
    // group (e.g. under `< <(...)`). The status line counts as touching the TTY: stderr is
    // still the terminal under a completion function, so `Fetching dependencies…` or
    // `Starting…` would be drawn over the prompt. It is muted before the update check, the
    // Java download and the daemon launch, every one of which may draw.
    let internal = args.first().is_some_and(|arg| INTERNAL_SENTINELS.iter().any(|s| arg == s));
    debug!("main: internal={}", internal);
    if internal { xek::mute(); }
    // This path is handed to the JVM as the JAR, and `update` renames it. A resolution that
    // landed on a directory or a missing file must stop here, legibly, rather than surface
    // downstream as `Invalid or corrupt jarfile` — or as a rename of whatever it hit.
    if !script.is_file() {
        eprintln!("{name}: [↯/x.1.1] could not locate its own executable — {} is not a file", script.display());
        std::process::exit(1);
    }
    // The configuration record follows the stub in this very file (spec/ethrcfg.md); read it
    // once, before anything consults the build id or the keys.
    let build_config = config::load(&script);
    debug!("main: build_id={} java_min={} java_pref={}", build_config.build_id, build_config.java_min, build_config.java_pref);
    let java_options = java_options::chosen(config::java_options());
    debug!("main: java_options={:?}", java_options);

    update::check_updates(&script, argv0.as_deref(), &args, &name);
    debug!("main: post-update-check");
    // From here a completion request is on the clock. Not before: a pending update is applied
    // by replacing this file, which must not be abandoned halfway.
    if args.first().is_some_and(|arg| arg == COMPLETIONS_SENTINEL) { deadline::arm(); }

    // From here until the session's handlers are installed, a signal is held for the
    // invocation, not taken by the launcher: the daemon may be seconds from existing. Not
    // before, since the update check may replace this process with the new executable, which
    // would begin again holding nothing; and not for an internal invocation, which installs
    // no handlers at all.
    if !internal { signals::hold(); }

    let base_dir = state::base_dir(&name);
    if let Err(reason) = state::prepare_base_dir(&base_dir) {
        xek::clear();
        eprintln!("\n[↯/x.1.2] The {name} state directory {} cannot be used: {reason}.", base_dir.display());
        std::process::exit(STARTUP_FAILURE_EXIT_CODE);
    }
    let build_file  = base_dir.join("build");
    let pid_file    = base_dir.join("pid");
    let socket_file = base_dir.join("socket");
    let fail_file   = base_dir.join("fail");
    let progress_file = base_dir.join("progress");
    let acceptance_file = base_dir.join("acceptance");
    let options_file = base_dir.join("java-options");
    debug!("main: base_dir={}", base_dir.display());

    // The composition this invocation's documents are written under, chosen from the
    // acceptance the daemon published (spec/layout.md). The freshness check below may ask the
    // daemon a question, so a provisional choice is made now — leniently, since the file may
    // be a dead daemon's leftover that the check is about to clear, and a daemon of another
    // base answers a question the way one that predates the question does: by closing the
    // connection. The binding choice is made once the daemon that will serve the invocation
    // is known to be up, which may be one this launcher is about to start.
    let composition = acceptance::load(&acceptance_file).unwrap_or_else(|_| bintel::Composition::base());

    state::backout(&fail_file, &pid_file, &name);
    // Nothing connects to a socket another user could have planted: the check comes before the
    // liveness probe and the `verify` that `check_state` may send (spec/layout.md, *Permissions*).
    if state::socket_ready(&socket_file) { require_private_socket(&socket_file, &name); }
    state::check_state(&pid_file, &build_file, &socket_file, &script, &composition);
    debug!("main: post check_state, pid_file_has_content={}", state::file_has_content(&pid_file));

    if !state::file_has_content(&pid_file) {
        let lock_path = base_dir.join("lock");
        match state::try_exclusive_lock(&lock_path) {
            Some(_lock) => {
                debug!("main: acquired lock, launching daemon");
                launch::launch(
                    &script, &name, &base_dir,
                    &build_file, &pid_file, &socket_file, &fail_file, &progress_file,
                    &options_file, &build_config, &java_options, download,
                );
                debug!("main: launch::launch returned");
            }
            None => {
                debug!("main: another launcher holds the lock; awaiting socket");
                await_daemon(&base_dir, &name, &pid_file, &socket_file, &fail_file, &progress_file, &options_file,
                    "another launcher held the startup lock but bound no socket");
            }
        }
    } else if !state::socket_ready(&socket_file) {
        // A daemon is recorded and alive, with no socket yet: one whose launcher did not stay
        // to see it start.
        debug!("main: a daemon is starting unattended; awaiting socket");
        await_daemon(&base_dir, &name, &pid_file, &socket_file, &fail_file, &progress_file, &options_file,
            "it was started by an earlier invocation but bound no socket");
    }
    state::backout(&fail_file, &pid_file, &name);

    if state::socket_ready(&socket_file) { require_private_socket(&socket_file, &name); }
    if let Err(error) = state::probe(&socket_file) {
        debug!("main: socket not alive ({}), exiting STARTUP_FAILURE", error);
        state::report_unreachable(&base_dir, &name, &socket_file, state::read_pid(&pid_file), started.elapsed(), &error);
        std::process::exit(STARTUP_FAILURE_EXIT_CODE);
    }
    debug!("main: socket is alive");

    // Java options take effect only when a daemon starts, so a daemon already running with
    // others is still the one this invocation gets; it is told so on stderr, unless it runs
    // behind the user's shell. "Different ones" rather than "these": the invocation may have
    // asked for none, where the running daemon has some.
    if !internal && java_options::recorded(&options_file) != java_options {
        xek::clear();
        eprintln!("[↯/x.1.3] Java options take effect only when the {name} daemon is not already running; it is running now with different ones, which it will keep until it has been shut down.");
    }
    let composition = negotiate(&acceptance_file, &name);

    if internal {
        std::process::exit(run_non_interactive(&socket_file, &script, &args, &composition, &name));
    }

    // The terminal is ours to reconfigure only when stdin is a terminal *and* this process is
    // in its foreground process group. A background job (`mytool > log &` under job control)
    // that called tcsetattr or read the terminal would be stopped by SIGTTOU or SIGTTIN; it is
    // treated instead as though its stdin were empty, and still forwards stdout and stderr.
    let stdin_tty = tty::stdin_is_tty();
    let foreground = tty::in_foreground();
    let attached = stdin_tty && foreground;
    debug!("main: stdin_tty={} foreground={} attached={}", stdin_tty, foreground, attached);

    let saved_tty = if attached { tty::save_tty_state() } else { tty::TtyState::detached() };
    // Raw mode, but guarded: Ctrl-C is still a signal, and until the session's own handlers
    // are installed it is held for the invocation (`signals::hold`, above). A second one ends
    // the launcher, with the terminal restored, so a daemon that never takes the connection,
    // or never reads `init`, can be interrupted from the keyboard.
    if attached {
        tty::own(saved_tty);
        tty::set_raw_mode();
    }

    // Query the terminal's background colour while we still own stdin/stdout
    // directly. Anything the user happens to type during the handshake is
    // returned as `leftover` and chained ahead of stdin into the forwarder so
    // no bytes are lost.
    let (bg_color, leftover) = if attached {
        tty::query_bg_color(Duration::from_millis(150))
    } else {
        (None, Vec::new())
    };
    debug!("main: bg_color={:?} leftover={}bytes", bg_color, leftover.len());

    let info = ClientInfo::collect(&script, invoked_as, &args, attached, bg_color.as_deref());
    debug!("main: connecting to daemon (pid={})", info.pid);
    let socket = match UnixStream::connect(&socket_file) {
        Ok(socket) => { debug!("main: connected to daemon"); socket },
        Err(e) => {
            debug!("main: connect failed: {}", e);
            tty::restore_tty_state(&saved_tty);
            state::report_unreachable(&base_dir, &name, &socket_file, state::read_pid(&pid_file), started.elapsed(), &e);
            std::process::exit(STARTUP_FAILURE_EXIT_CODE);
        }
    };

    // Stdin is forwarded from a foreground terminal or from anything that is not a terminal
    // (a pipe, a file). A terminal we may not read — a background job — is presented to the
    // daemon as already at end-of-file. The session's `mode` documents — a command asking for
    // a cooked (canonical) terminal, ordinary echo and line editing, instead of the raw mode
    // set above, for raw mode back afterwards, or for the keys that generate signals — apply
    // only to a terminal we are entitled to reconfigure.
    let stdin: session::Stdin =
        if attached { session::Stdin::Terminal { leftover } }
        else if !stdin_tty { session::Stdin::Reader(Box::new(std::io::stdin())) }
        else { session::Stdin::Ended };
    let session = session::open(socket, &info, composition, session::Options {
        tty: if attached { Some(saved_tty) } else { None },
        stdin,
    });

    // Set to the terminating signal's number (or, on Windows, the exit code for the console
    // event) once the daemon has accepted a termination the launcher must follow.
    let termination = Arc::new(AtomicI32::new(0));
    signals::install(session.signaler(), termination.clone(), saved_tty, attached);
    #[cfg(windows)]
    if info.stdout_tty { signals::watch_for_resize(); }

    // When termination is flagged, stop writing the invocation's stdout at once, then bound
    // the wait for the session to end: the daemon ends it when the invocation does, but an
    // invocation that accepted the signal and then ignored it must not keep the launcher
    // alive.
    let monitor_session = session.clone();
    let monitor_flag = termination.clone();
    std::thread::spawn(move || {
        while monitor_flag.load(Ordering::SeqCst) == 0 { std::thread::sleep(TERMINATION_POLL); }
        monitor_session.discard_stdout();
        std::thread::sleep(TERMINATION_GRACE);
        monitor_session.close();
    });

    let outcome = session.wait();
    tty::restore_tty_state(&saved_tty);

    let signal = termination.load(Ordering::SeqCst);
    if signal != 0 {
        debug!("main: terminated by signal {}; dying by it", signal);
        signals::die(signal);
    }
    std::process::exit(conclude(outcome, &name));
}

// Waits for a daemon this launcher did not start to bind its socket, by the same rule as the
// launcher doing the spawning: a cold Burdock cache being fetched by that daemon is progress
// here too. Exits, with `unbound` as the reason when there is no better one, if it never does.
#[allow(clippy::too_many_arguments)]
fn await_daemon(
    base_dir: &Path, name: &str, pid_file: &Path, socket_file: &Path, fail_file: &Path,
    progress_file: &Path, options_file: &Path, unbound: &str,
) {
    let debugger = java_options::suspended(&java_options::recorded(options_file));
    let outcome = launch::await_startup(socket_file, fail_file, progress_file, None, debugger.as_deref());
    xek::clear();
    if !matches!(outcome, launch::Outcome::Bound) {
        debug!("main: socket did not appear");
        state::abort(fail_file);
        let reason = match outcome {
            launch::Outcome::Idle(Some(_)) => launch::idle_reason(&outcome),
            _ => unbound.to_string(),
        };
        state::report_failure(base_dir, name, &reason);
        state::backout(fail_file, pid_file, name);
        std::process::exit(1);
    }
}

// The launcher's exit status from the session's end. A daemon that closed the connection
// without a word did not understand `init`: it speaks another protocol, which is said here
// since a daemon that publishes no acceptance cannot be told apart from one before connecting.
fn conclude(outcome: session::Outcome, name: &str) -> i32 {
    match outcome {
        session::Outcome::Exited(code) => code,
        session::Outcome::Refused => {
            xek::clear();
            eprintln!("\n[↯/x.1.4] The {name} daemon speaks another launcher protocol: it ended the session without answering.");
            STARTUP_FAILURE_EXIT_CODE
        }
        session::Outcome::Dropped => {
            eprintln!("\n[↯/x.1.5] The {name} daemon ended the session without reporting the exit status.");
            STARTUP_FAILURE_EXIT_CODE
        }
    }
}

// Every argument after the executable belongs to the application: the launcher reserves none.
fn parse_arguments(raw: Vec<OsString>) -> (PathBuf, Vec<OsString>) {
    let executable = raw.first().cloned().unwrap_or_default();
    let args = raw[raw.len().min(1)..].to_vec();
    let script = resolve_script(&executable.to_string_lossy(), std::env::current_exe().ok());
    (strip_extended_prefix(script), args)
}

// The file the client hands the JVM is its OWN executable — stub, record and JAR are one file
// (spec/ethrcfg.md) — so ask the operating system for it. argv[0] cannot answer: a $PATH
// lookup leaves a bare name there, and canonicalizing a bare name resolves it against the
// CURRENT DIRECTORY, so a launcher run beside anything of the same name launched that instead
// (`Invalid or corrupt jarfile …`), and `update::check_updates` would have renamed it.
//
// A socket owned by another user, or open to one, is refused before anything is sent on it.
fn require_private_socket(socket_file: &Path, name: &str) {
    if let Err(reason) = state::socket_private(socket_file) {
        xek::clear();
        eprintln!("\n[↯/x.1.6] The {name} daemon socket {} is not trusted: {reason}.", socket_file.display());
        std::process::exit(STARTUP_FAILURE_EXIT_CODE);
    }
}

// `current_exe` is taken as an argument rather than read here so that the fallback arm below,
// which is unreachable in practice, is still testable.
fn resolve_script(executable: &str, current_exe: Option<PathBuf>) -> PathBuf {
    if let Some(path) = current_exe { return path; }

    // `current_exe` fails only in exotic cases — the binary unlinked mid-run, or /proc not
    // mounted. Fall back to argv[0], read the way `execvp` reads it: a name with no separator
    // came from $PATH and is not a relative path.
    if argv0_is_path(executable) {
        if let Ok(path) = std::fs::canonicalize(executable) { return path; }
    } else if let Some(path) = java::which(executable) {
        return path;
    }

    PathBuf::from(executable)
}

// True when argv[0] names a path rather than a command found on $PATH.
fn argv0_is_path(executable: &str) -> bool {
    Path::new(executable).parent().is_some_and(|parent| !parent.as_os_str().is_empty())
}

// On Windows, `std::fs::canonicalize` returns the extended-length form
// (`\\?\C:\…`). Java's JAR loader can read the manifest of a JAR opened via
// `\\?\…` but cannot load class entries from it, so the daemon launches with
// `Could not find or load main class …` even though the class is in the JAR.
// Strip the prefix back to a conventional drive-letter path on Windows; on
// Unix this is a no-op.
fn strip_extended_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{}", rest));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

// The composition to write under, or a legible failure: a daemon whose acceptance names
// another base cannot be spoken to at all, and saying so here beats a connection the daemon
// silently closes. A daemon that published nothing is sent the base alone.
fn negotiate(acceptance_file: &Path, name: &str) -> bintel::Composition {
    match acceptance::load(acceptance_file) {
        Ok(composition) => {
            debug!("main: composition depth={} signature={}", composition.depth, acceptance::hex(&composition.signature));
            composition
        }
        Err(mismatch) => {
            xek::clear();
            eprintln!(
                "\n[↯/x.1.7] The {name} daemon speaks another launcher protocol: its schema is {}, this launcher's is {}.",
                acceptance::hex(&mismatch.daemon_base), acceptance::hex(&bintel::BASE),
            );
            std::process::exit(STARTUP_FAILURE_EXIT_CODE);
        }
    }
}

fn run_non_interactive(socket_file: &Path, script: &Path, args: &[OsString], composition: &bintel::Composition, name: &str) -> i32 {
    debug_log(format!(
        "run_non_interactive socket={} args={:?}", socket_file.display(), args,
    ));

    let info = ClientInfo::collect(script, None, args, false, None);
    let socket = match UnixStream::connect(socket_file) {
        Ok(socket) => { debug_log("connected"); socket }
        Err(error) => {
            debug_log(format!("connect failed: {}", error));
            return STARTUP_FAILURE_EXIT_CODE;
        }
    };

    // Nothing is forwarded from stdin, so the invocation sees it at end-of-file at once; the
    // terminal is never touched.
    let session = session::open(socket, &info, composition.clone(), session::Options { tty: None, stdin: session::Stdin::Ended });
    let outcome = session.wait();
    debug_log(format!("session over: {:?}", outcome));
    conclude(outcome, name)
}

impl ClientInfo {
    // Arguments, environment, working directory and script path cross the wire as UTF-8
    // text (the protocol's scalars must be valid UTF-8), so a value that is not — a byte
    // sequence that is not UTF-8 on Unix, an unpaired surrogate on Windows — is carried with
    // U+FFFD in place of what could not be represented, exactly as the JVM itself would
    // decode it. That is a documented loss, not a crash: see `spec/launcher.md`.
    pub fn collect(
        script: &Path,
        invoked_as: Option<String>,
        args: &[OsString],
        stdin_tty: bool,
        bg_color: Option<&str>,
    ) -> Self {
        let stdout_tty = tty::stdout_is_tty();
        let stderr_tty = tty::stderr_is_tty();
        let size = tty::terminal_size();
        let mut raw: Vec<protocol::Raw> = Vec::new();
        for (index, arg) in args.iter().enumerate() {
            if let Some(entry) = protocol::Raw::of("argument", Some(index), arg) { raw.push(entry); }
        }
        let mut env: Vec<String> = env::vars_os()
            .filter(|(name, _)| {
                // Strip any inherited COLUMNS/LINES/TERMINAL_BG; if we detected real
                // values from the tty, ours are authoritative for this client, and if
                // we didn't, inherited values are unreliable across a shared-daemon
                // pipeline.
                let n = name.to_string_lossy();
                let strip_size = size.is_some() && (n == "COLUMNS" || n == "LINES");
                let strip_bg = bg_color.is_some() && n == "TERMINAL_BG";
                !(strip_size || strip_bg)
            })
            .map(|(name, value)| {
                let mut entry = OsString::new();
                entry.push(&name);
                entry.push("=");
                entry.push(&value);
                entry
            })
            .enumerate()
            .map(|(index, entry)| {
                if let Some(value) = protocol::Raw::of("environment", Some(index), &entry) { raw.push(value); }
                entry.to_string_lossy().into_owned()
            })
            .collect();
        if let Some((cols, rows)) = size {
            env.push(format!("COLUMNS={}", cols));
            env.push(format!("LINES={}", rows));
        }
        if let Some(bg) = bg_color {
            env.push(format!("TERMINAL_BG={}", bg));
        }
        ClientInfo {
            pid: std::process::id(),
            user_id: user_info::uid(),
            user_name: user_info::username(),
            script: script.to_string_lossy().into_owned(),
            invoked_as,
            pwd: env::current_dir()
                .map(|path| {
                    if let Some(value) = protocol::Raw::of("pwd", None, path.as_os_str()) { raw.push(value); }
                    path.to_string_lossy().into_owned()
                })
                .unwrap_or_default(),
            args: args.iter().map(|arg| arg.to_string_lossy().into_owned()).collect(),
            env,
            // Whether stdin is a terminal is passed in rather than probed here: the
            // non-interactive path deliberately reports `false` even from a terminal, so
            // that `cooked` blocks do not wait on a control channel it never opens. Nothing
            // makes the output streams worth lying about, so those are asked directly.
            stdin_tty,
            stdout_tty,
            stderr_tty,
            umask: tty::umask(),
            size: if stdout_tty { size } else { None },
            codepages: tty::codepages(),
            descriptors: descriptors::inherited(),
            raw,
        }
    }
}

// Who is invoking. On Unix the real user id (`uid`) identifies the invocation, and the
// effective one (`effective_uid`) the daemon's own file access; they differ under setuid,
// and neither is authenticated by the daemon. On Windows both are the user's SID, which is
// the identity Windows itself uses; the username is only what the environment says.
pub mod user_info {
    #[cfg(unix)]
    pub fn uid() -> String { unsafe { libc::getuid() }.to_string() }

    #[cfg(unix)]
    pub fn effective_uid() -> String { unsafe { libc::geteuid() }.to_string() }

    #[cfg(unix)]
    pub fn username() -> String {
        std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_default()
    }

    #[cfg(windows)]
    pub fn uid() -> String { sid().unwrap_or_default() }

    #[cfg(windows)]
    pub fn effective_uid() -> String { uid() }

    #[cfg(windows)]
    pub fn username() -> String { std::env::var("USERNAME").unwrap_or_default() }

    // The SID of the user this process runs as, as text (`S-1-5-21-…`), from the process
    // token. Empty on any failure: the daemon treats an empty identity as unknown.
    #[cfg(windows)]
    fn sid() -> Option<String> {
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
        use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 { return None; }
            let mut needed: u32 = 0;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            let mut buffer = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token, TokenUser, buffer.as_mut_ptr() as *mut _, needed, &mut needed,
            );
            CloseHandle(token);
            if ok == 0 { return None; }
            let user = &*(buffer.as_ptr() as *const TOKEN_USER);
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 { return None; }
            let mut length = 0;
            while *text.add(length) != 0 { length += 1; }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text as HLOCAL);
            Some(sid)
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_millis() as u64).unwrap_or(0)
}

fn debug_log(message: impl AsRef<str>) {
    if !settings::tracing() { return; }
    let log_path = std::env::temp_dir().join("ethereal-launcher.log");
    if let Ok(mut log_file) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(log_file, "[{}] {}", std::process::id(), message.as_ref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(values: &[&str]) -> Vec<OsString> { values.iter().map(OsString::from).collect() }

    #[test]
    fn every_argument_reaches_the_application() {
        let (_, args) = parse_arguments(os(&["mytool", "--download", "--install-java"]));
        assert_eq!(args, os(&["--download", "--install-java"]));
    }

    #[test]
    fn internal_sentinels_are_only_the_first_argument() {
        let internal = |args: &[&str]| {
            os(args).first().is_some_and(|arg| INTERNAL_SENTINELS.iter().any(|s| arg == s))
        };
        assert!(internal(&["{completions}", "zsh"]));
        assert!(internal(&["{admin}"]));
        assert!(!internal(&["run", "{admin}"]));
        assert!(!internal(&[]));
    }

    #[test]
    fn a_bare_name_is_not_a_path_but_anything_with_a_separator_is() {
        assert!(!argv0_is_path("flame"));
        assert!(argv0_is_path("./flame"));
        assert!(argv0_is_path("bin/flame"));
        assert!(argv0_is_path("/usr/local/bin/flame"));
    }

    // The regression: argv[0] is a bare `flame` after a $PATH lookup, and the working
    // directory holds something of that name. `Cargo.toml` stands in for it — cargo runs
    // tests with the crate root as the working directory, so it is a real neighbour, and no
    // test needs to write a file or move the (process-wide) working directory to prove it.
    #[test]
    fn a_bare_name_never_resolves_against_the_working_directory() {
        let exe = PathBuf::from("/opt/xek/bin/flame");
        let neighbour = std::env::current_dir().unwrap().join("Cargo.toml");
        assert!(neighbour.is_file(), "expected the crate root as the test working directory");

        let resolved = resolve_script("Cargo.toml", Some(exe.clone()));
        assert_eq!(resolved, exe);
        assert_ne!(resolved, neighbour);

        // …and with no `current_exe` to fall back on, it is still not the neighbour.
        assert_ne!(resolve_script("Cargo.toml", None), neighbour);
    }

    #[test]
    fn the_running_executable_wins_over_a_path_shaped_argv0() {
        let exe = PathBuf::from("/opt/xek/bin/flame");
        assert_eq!(resolve_script("./Cargo.toml", Some(exe.clone())), exe);
    }

    #[test]
    fn without_current_exe_a_path_shaped_argv0_is_canonicalized() {
        let expected = std::fs::canonicalize("Cargo.toml").unwrap();
        assert_eq!(resolve_script("./Cargo.toml", None), expected);
    }

    #[cfg(unix)]
    #[test]
    fn without_current_exe_a_bare_name_is_looked_up_on_the_path() {
        let resolved = resolve_script("sh", None);
        assert!(resolved.is_absolute(), "expected a $PATH hit, got {}", resolved.display());
        assert_eq!(resolved.file_name().unwrap(), "sh");
    }

    #[test]
    fn an_unresolvable_argv0_is_returned_unchanged() {
        let missing = "xek-no-such-command-9f3a1c";
        assert_eq!(resolve_script(missing, None), PathBuf::from(missing));
    }

    #[cfg(unix)]
    #[test]
    fn arguments_that_are_not_utf8_are_carried_lossily_rather_than_panicking() {
        use std::os::unix::ffi::OsStringExt;
        let args = vec![OsString::from_vec(vec![b'a', 0xff, b'b'])];
        let info = ClientInfo::collect(Path::new("/x"), None, &args, false, None);
        assert_eq!(info.args, vec!["a\u{fffd}b".to_string()]);
        // …and the bytes travel beside it, so the daemon can recover what was typed.
        let raws: Vec<&protocol::Raw> = info.raw.iter().filter(|r| r.kind == "argument").collect();
        assert_eq!(raws.len(), 1);
        assert_eq!((raws[0].index, &raws[0].bytes), (Some(0), &vec![b'a', 0xff, b'b']));
        // A value the text carries exactly has no raw form.
        let plain = vec![OsString::from("plain")];
        let info = ClientInfo::collect(Path::new("/x"), None, &plain, false, None);
        assert!(info.raw.iter().all(|r| r.kind != "argument"));
    }
}
