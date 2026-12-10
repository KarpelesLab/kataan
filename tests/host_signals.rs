//! OS signals (`src/host/signals.rs`): `process.on('SIGINT')` and friends,
//! `process.kill`, `child.kill` and a killed child's `'exit'` signal, run
//! against the `kataan` binary as child processes that get real signals.
//! Every expected output was recorded from Node 22.13 running the same
//! source (`node -e`).
#![cfg(feature = "cli")]

use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;

/// Runs `kataan run -e <source>` and returns (stdout, stderr, exit code).
fn run_e(source: &str) -> (String, String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", "-e", source])
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// Writes `source` to a fresh temp file `<tag>.js` and runs `kataan run` on
/// it; returns (stdout, stderr, exit code).
fn run_file(tag: &str, source: &str) -> (String, String, Option<i32>) {
    let dir = std::env::temp_dir().join(format!("kataan-signals-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let file = dir.join(format!("{tag}.js"));
    std::fs::write(&file, source).expect("write fixture");
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", file.to_str().expect("utf-8 path")])
        .output()
        .expect("spawn kataan");
    let _ = std::fs::remove_dir_all(&dir);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// A process's listener alone does not keep it running (Node's signal
/// handles are unref'd), and adding / removing listeners leaves the exit
/// alone.
#[test]
fn listener_alone_does_not_keep_the_process_alive() {
    let (out, err, code) = run_e(
        "process.on('SIGINT', () => {}); const f = () => {}; process.on('SIGTERM', f); \
         process.off('SIGTERM', f); console.log('a', process.listenerCount('SIGINT'), \
         process.listenerCount('SIGTERM'))",
    );
    assert_eq!(out, "a 1 0\n", "stderr: {err}");
    assert_eq!(code, Some(0));
}

/// `process.kill`'s argument checks and errors (portable ones).
#[test]
fn process_kill_validation() {
    let (out, err, code) = run_e(
        r#"function t(f) { try { console.log(f()); } catch (e) { console.log(e.name, e.code, e.message); } }
t(() => process.kill(process.pid, 'SIGFOO'));
t(() => process.kill('x'));
t(() => process.kill(1.5));
t(() => process.kill(null));
t(() => process.kill({}));
t(() => process.kill(process.pid, 1.5));
t(() => process.kill(process.pid, 0));
t(() => process.kill(String(process.pid), 0));
t(() => process.kill.length);"#,
    );
    assert_eq!(
        out,
        "TypeError ERR_UNKNOWN_SIGNAL Unknown signal: SIGFOO\n\
         TypeError ERR_INVALID_ARG_TYPE The \"pid\" argument must be of type number. Received type string ('x')\n\
         TypeError ERR_INVALID_ARG_TYPE The \"pid\" argument must be of type number. Received type number (1.5)\n\
         TypeError ERR_INVALID_ARG_TYPE The \"pid\" argument must be of type number. Received null\n\
         TypeError ERR_INVALID_ARG_TYPE The \"pid\" argument must be of type number. Received an instance of Object\n\
         TypeError ERR_UNKNOWN_SIGNAL Unknown signal: 1.5\n\
         true\n\
         true\n\
         2\n",
        "stderr: {err}"
    );
    assert_eq!(code, Some(0));
}

/// A process that does not exist is `ESRCH`.
#[test]
fn process_kill_missing_process() {
    // (A pid above every platform's limit.)
    let (out, err, _) = run_e(
        "try { process.kill(2147483646, 0); } catch (e) { console.log(e.name, e.code, e.message, e.syscall, Object.keys(e).join()); }",
    );
    assert_eq!(
        out, "Error ESRCH kill ESRCH kill errno,code,syscall\n",
        "stderr: {err}"
    );
}

/// As in Node, `process`'s own `newListener` / `removeListener` listeners
/// watch signals (`startListeningIfSignal` / `stopListeningIfSignal`, after
/// the `multipleResolves` pair every thread has); a worker has only the
/// latter. A user's listeners on those events see every add / remove.
#[test]
fn signal_watching_listeners_match_node() {
    let (out, err, code) = run_file(
        "newlistener",
        r#"const { Worker } = require('worker_threads');
const names = (ev) => process.listeners(ev).map((f) => f.name);
console.log(process.listenerCount('newListener'), process.listenerCount('removeListener'), names('newListener'), names('removeListener'));
const seen = [];
process.on('newListener', (t) => seen.push('+' + String(t)));
process.on('removeListener', (t) => seen.push('-' + String(t)));
const f = () => {};
process.on('SIGINT', f);
process.once('SIGTERM', f);
process.off('SIGINT', f);
process.removeAllListeners('SIGTERM');
console.log(seen.join(' '), process.listenerCount('SIGINT'), process.listenerCount('SIGTERM'));
const w = new Worker("const p = process; require('worker_threads').parentPort.postMessage([p.listenerCount('newListener'), p.listenerCount('removeListener')].join(' '))", { eval: true });
w.on('message', (m) => console.log('worker', m));
"#,
    );
    assert_eq!(
        out,
        "2 2 [ '', 'startListeningIfSignal' ] [ '', 'stopListeningIfSignal' ]\n\
         +removeListener +SIGINT +SIGTERM -SIGINT -SIGTERM 0 0\n\
         worker 1 1\n",
        "stderr: {err}"
    );
    assert_eq!(code, Some(0));
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Sends signal `sig` (a name without `SIG`) to `pid` with the `kill`
    /// utility.
    fn send(pid: u32, sig: &str) {
        let ok = Command::new("kill")
            .args(["-s", sig, &pid.to_string()])
            .status()
            .expect("run kill")
            .success();
        assert!(ok, "kill -s {sig} {pid}");
    }

    /// Runs `kataan run -e <source>`, waits for it to print `ready`, sends
    /// it `sig`, and returns its whole stdout and its exit status.
    fn signal_run(source: &str, sig: &str) -> (String, std::process::ExitStatus) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kataan"))
            .args(["run", "-e", source])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn kataan");
        let pid = child.id();
        // A watchdog, so a regression hangs no test.
        let (done, watch) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            if watch.recv_timeout(Duration::from_secs(60)).is_err() {
                let _ = Command::new("kill")
                    .args(["-s", "KILL", &pid.to_string()])
                    .status();
            }
        });
        let mut out = child.stdout.take().expect("stdout");
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        while !String::from_utf8_lossy(&got).contains("ready\n") {
            let n = out.read(&mut buf).expect("read stdout");
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        send(pid, sig);
        out.read_to_end(&mut got).expect("read stdout");
        let status = child.wait().expect("wait");
        let _ = done.send(());
        (String::from_utf8_lossy(&got).into_owned(), status)
    }

    const KEEP_ALIVE: &str = "setInterval(() => {}, 1000); console.log('ready')";

    /// Without listeners SIGINT / SIGTERM / SIGHUP / SIGUSR1 end the process,
    /// which the parent sees killed by that signal (not an exit code).
    #[test]
    fn unhandled_signals_kill() {
        for (sig, num) in [("INT", 2), ("TERM", 15), ("HUP", 1)] {
            let (out, status) = signal_run(KEEP_ALIVE, sig);
            assert_eq!(out, "ready\n");
            assert_eq!(status.code(), None, "{sig}");
            assert_eq!(status.signal(), Some(num), "{sig}");
        }
    }

    /// A SIGINT listener runs (with the name and number) instead of the
    /// process dying, and the process then ends normally.
    #[test]
    fn sigint_listeners_all_run() {
        let (out, status) = signal_run(
            "const t = setInterval(() => {}, 1000); \
             process.on('SIGINT', (s, n) => { console.log('h1', s, n); clearInterval(t); }); \
             process.on('SIGINT', () => console.log('h2')); console.log('ready')",
            "INT",
        );
        assert_eq!(out, "ready\nh1 SIGINT 2\nh2\n");
        assert_eq!(status.code(), Some(0));
    }

    /// A SIGTERM listener is called on `process` with two arguments, and
    /// can end the process through `process.exit` (`'exit'` runs).
    #[test]
    fn sigterm_listener_and_exit() {
        let (out, status) = signal_run(
            "const t = setInterval(() => {}, 1000); \
             process.on('SIGTERM', function () { console.log('term', this === process, arguments.length); clearInterval(t); }); \
             console.log('ready')",
            "TERM",
        );
        assert_eq!(out, "ready\nterm true 2\n");
        assert_eq!(status.code(), Some(0));
        let (out, status) = signal_run(
            "process.on('exit', (c) => console.log('exit', c)); setInterval(() => {}, 1000); \
             process.on('SIGTERM', () => { console.log('term'); process.exit(3); }); console.log('ready')",
            "TERM",
        );
        assert_eq!(out, "ready\nterm\nexit 3\n");
        assert_eq!(status.code(), Some(3));
    }

    /// Removing the last listener puts the default back: the signal kills.
    #[test]
    fn removing_the_listener_restores_the_default() {
        let (out, status) = signal_run(
            "setInterval(() => {}, 1000); const f = () => {}; process.on('SIGINT', f); \
             process.off('SIGINT', f); console.log('ready')",
            "INT",
        );
        assert_eq!(out, "ready\n");
        assert_eq!(status.signal(), Some(2));
        // A `once` listener re-raising the signal: it runs, then the
        // default disposition ends the process.
        let (out, status) = signal_run(
            "setInterval(() => {}, 1000); process.once('SIGTERM', () => { console.log('once'); \
             process.kill(process.pid, 'SIGTERM'); }); console.log('ready')",
            "TERM",
        );
        assert_eq!(out, "ready\nonce\n");
        assert_eq!(status.signal(), Some(15));
    }

    /// SIGUSR1 has a listener here like any other signal (no inspector).
    #[test]
    fn sigusr1_listener() {
        let (out, status) = signal_run(
            "const t = setInterval(() => {}, 1000); \
             process.on('SIGUSR1', (s) => { console.log('usr1', s); clearInterval(t); }); console.log('ready')",
            "USR1",
        );
        assert_eq!(out, "ready\nusr1 SIGUSR1\n");
        assert_eq!(status.code(), Some(0));
    }

    /// SIGWINCH without a terminal (and without listeners) is ignored.
    #[test]
    fn sigwinch_without_tty() {
        let (out, status) = signal_run(
            "setTimeout(() => console.log('done'), 300); console.log('ready', process.listenerCount('SIGWINCH'))",
            "WINCH",
        );
        assert_eq!(out, "ready 0\ndone\n");
        assert_eq!(status.code(), Some(0));
    }

    /// `process.kill(process.pid, sig)` delivers asynchronously to every
    /// listener; `removeAllListeners` takes the handler out. (Each kill is
    /// sent once the previous one arrived: the OS merges a standard signal
    /// sent again while it is still pending, in Node too.)
    #[test]
    fn self_delivery() {
        let (out, err, code) = run_e(
            r#"const seen = [];
let step = 0;
process.on('SIGUSR2', (s, n) => seen.push('f:' + s + n));
process.on('SIGUSR2', (s, n) => {
  seen.push('g:' + s + n);
  if (++step === 1) {
    process.kill(process.pid, 'SIGUSR2');
    return;
  }
  console.log(seen.join(' '));
  process.removeAllListeners('SIGUSR2');
  console.log('count', process.listenerCount('SIGUSR2'));
  process.on('SIGHUP', () => { console.log('hup'); clearTimeout(t); });
  process.kill(process.pid, 'SIGHUP');
});
const t = setTimeout(() => console.log('timeout'), 30000);
process.kill(process.pid, 'SIGUSR2');
console.log('sync', seen.length);"#,
        );
        // (SIGUSR2's number is the platform's: 31 on Apple systems.)
        let n = if cfg!(target_vendor = "apple") {
            31
        } else {
            12
        };
        let want =
            format!("sync 0\nf:SIGUSR2{n} g:SIGUSR2{n} f:SIGUSR2{n} g:SIGUSR2{n}\ncount 0\nhup\n");
        assert_eq!(out, want, "stderr: {err}");
        assert_eq!(code, Some(0));
    }

    /// SIGKILL / SIGSTOP cannot be caught: adding a listener throws
    /// `uv_signal_start EINVAL` and the listener is not added. Signal
    /// numbers no signal has are `kill EINVAL`.
    #[test]
    fn uncatchable_signals() {
        let (out, err, _) = run_e(
            r#"function t(f) { try { console.log(f()); } catch (e) { console.log(e.name, e.code, e.message, e.errno, e.syscall, Object.keys(e).join()); } }
t(() => process.on('SIGKILL', () => {}) && 'added');
t(() => process.listenerCount('SIGKILL'));
t(() => process.on('SIGSTOP', () => {}) && 'added');
t(() => process.kill(process.pid, 99));"#,
        );
        assert_eq!(
            out,
            "Error EINVAL uv_signal_start EINVAL -22 uv_signal_start errno,code,syscall\n\
             0\n\
             Error EINVAL uv_signal_start EINVAL -22 uv_signal_start errno,code,syscall\n\
             Error EINVAL kill EINVAL -22 kill errno,code,syscall\n",
            "stderr: {err}"
        );
    }

    /// `child.kill(sig)` sends a real signal; the child's `'exit'` /
    /// `'close'` report it; `kill(0)` probes; unknown signals throw.
    #[test]
    fn child_kill_reports_the_signal() {
        let (out, err, code) = run_file(
            "child",
            r#"const { spawn } = require('child_process');
const c = spawn(process.execPath, ['run', '-e', "setInterval(() => {}, 1000); console.log('ready')"]);
try { c.kill('SIGFOO'); } catch (e) { console.log(e.code, e.message); }
try { c.kill(99); } catch (e) { console.log(e.code, e.message); }
c.stdout.once('data', () => {
  console.log('probe', c.kill(0));
  console.log('sent', c.kill('sigusr2'), c.killed);
});
c.on('exit', (code, sig) => console.log('exit', code, sig, c.signalCode, c.kill(0)));
c.on('close', (code, sig) => console.log('close', code, sig));"#,
        );
        assert_eq!(
            out,
            "ERR_UNKNOWN_SIGNAL Unknown signal: SIGFOO\n\
             ERR_UNKNOWN_SIGNAL Unknown signal: 99\n\
             probe true\n\
             sent true true\n\
             exit null SIGUSR2 SIGUSR2 false\n\
             close null SIGUSR2\n",
            "stderr: {err}"
        );
        assert_eq!(code, Some(0));
    }

    /// Only the main thread's `process` gets signals: a worker's listeners
    /// are plain events (and a SIGKILL one does not throw there).
    #[test]
    fn workers_get_no_signals() {
        let (out, err, code) = run_file(
            "worker",
            r#"const { Worker, isMainThread, parentPort } = require('worker_threads');
if (isMainThread) {
  const w = new Worker(__filename);
  process.on('SIGUSR2', () => {
    console.log('main got usr2');
    // (Time for a wrongly delivered worker message to show.)
    setTimeout(() => { w.terminate(); process.removeAllListeners('SIGUSR2'); }, 100);
  });
  w.on('message', (m) => {
    console.log('worker says', m);
    if (m === 'no throw') process.kill(process.pid, 'SIGUSR2');
  });
} else {
  process.on('SIGUSR2', () => parentPort.postMessage('worker got usr2'));
  let r;
  try { process.on('SIGKILL', () => {}); r = 'no throw'; } catch (e) { r = e.message; }
  parentPort.postMessage(r);
  setInterval(() => {}, 1000);
}
"#,
        );
        assert_eq!(
            out, "worker says no throw\nmain got usr2\n",
            "stderr: {err}"
        );
        assert_eq!(code, Some(0));
    }

    /// Output still buffered for a pipe when a signal's default action
    /// ends the process is written out first (Node writes pipes
    /// synchronously, so it loses nothing either), and the parent still
    /// sees the process killed by that signal. (Run as a process-group
    /// leader so `kill(-pid)` reaches it without `process.kill`'s own
    /// flush of a self-kill.)
    #[test]
    fn buffered_stdout_survives_a_fatal_signal() {
        use std::os::unix::process::CommandExt;
        for (sig, num) in [("SIGTERM", 15), ("SIGINT", 2), ("SIGHUP", 1)] {
            // (One large write, still in the buffer when the signal comes.)
            let src = format!(
                "let s = ''; for (let i = 0; i < 2000; i++) s += 'line ' + i + '\\n'; \
                 process.stdout.write(s + 'end\\n'); \
                 process.kill(-process.pid, '{sig}'); setTimeout(() => console.log('not reached'), 5000)"
            );
            let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
                .args(["run", "-e", &src])
                .process_group(0)
                .stdin(Stdio::null())
                .output()
                .expect("spawn kataan");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut want: String = (0..2000).map(|i| format!("line {i}\n")).collect();
            want.push_str("end\n");
            assert!(
                stdout == want,
                "{sig}: {} bytes, ends {:?}",
                stdout.len(),
                stdout.get(stdout.len().saturating_sub(20)..)
            );
            assert_eq!(out.status.signal(), Some(num), "{sig}");
        }
    }

    /// As Node does at startup, signals inherited as ignored (a shell's
    /// `trap '' INT`, `nohup`) get their default action back: SIGINT and
    /// SIGHUP kill the process again. On Linux the ignored set is then
    /// exactly Node's: SIGPIPE and SIGXFSZ.
    #[test]
    fn inherited_ignored_signals_are_reset() {
        let src = if cfg!(target_os = "linux") {
            "console.log(require('fs').readFileSync('/proc/self/status', 'utf8').match(/SigIgn:\\s*(\\w+)/)[1]); \
             setInterval(() => {}, 1000); console.log('ready')"
        } else {
            KEEP_ALIVE
        };
        for (sig, num) in [("INT", 2), ("HUP", 1)] {
            let mut child = Command::new("sh")
                .args([
                    "-c",
                    "trap '' INT HUP; exec \"$0\" run -e \"$1\"",
                    env!("CARGO_BIN_EXE_kataan"),
                    src,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn sh");
            let pid = child.id();
            // A watchdog, so a regression (the signal still ignored) hangs
            // no test.
            let (done, watch) = mpsc::channel::<()>();
            std::thread::spawn(move || {
                if watch.recv_timeout(Duration::from_secs(30)).is_err() {
                    let _ = Command::new("kill")
                        .args(["-s", "KILL", &pid.to_string()])
                        .status();
                }
            });
            let mut out = child.stdout.take().expect("stdout");
            let mut got = Vec::new();
            let mut buf = [0u8; 256];
            while !String::from_utf8_lossy(&got).contains("ready\n") {
                let n = out.read(&mut buf).expect("read stdout");
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            send(pid, sig);
            out.read_to_end(&mut got).expect("read stdout");
            let status = child.wait().expect("wait");
            let _ = done.send(());
            let got = String::from_utf8_lossy(&got);
            if cfg!(target_os = "linux") {
                assert_eq!(got, "0000000001001000\nready\n", "{sig}");
            }
            assert_eq!(status.signal(), Some(num), "{sig}: {got}");
        }
    }
}
