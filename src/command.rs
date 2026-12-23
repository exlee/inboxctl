//! Running an external program and waiting for it with a deadline.
//!
//! Two callers need this: the credential command in [`crate::content::email`], which
//! asks a keychain for a password, and the message actions in
//! [`crate::rules::message_actions`], which ask a program of the reader's what
//! buttons to offer for a message. Both run on a worker thread, never on the
//! event loop.
//!
//! The shell lives here so the `sh -c` spelling exists once. macOS is the
//! first target and not the only one, so the Windows arm sits beside it
//! instead of being left for later.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How often the waiting thread looks at a running child. Short enough that
/// a cancelled action stops being charged for within a frame or two, long
/// enough that waiting costs nothing measurable.
const POLL: Duration = Duration::from_millis(10);

/// Builds a command that runs `command` through the platform's shell.
///
/// Only text the reader wrote goes through here: a credential command from
/// `config.toml`, or the `command` of a button an action program offered.
/// The action program itself is run directly, with no shell between.
pub fn shell(command: &str) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
}

/// A credential command started by [`spawn_credential`], still running.
pub struct Spawned {
    pid: u32,
    inner: Inner,
}

#[cfg(target_os = "macos")]
type Inner = disclaimed::Process;
#[cfg(not(target_os = "macos"))]
type Inner = Child;

impl Spawned {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Waits at most `timeout` for the command to end. A command still
    /// running then is killed, and the answer is a `TimedOut` error: a
    /// prompt nobody answers must not hold the thread that asked.
    pub fn output_within(self, timeout: Duration) -> std::io::Result<std::process::Output> {
        let pid = self.pid;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("credential-command".to_string())
            .spawn(move || {
                let _ = sender.send(self.output());
            })?;
        match receiver.recv_timeout(timeout) {
            Ok(output) => output,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // The reading thread reaps the child only after its pipes
                // close, so the pid still names this child here.
                #[cfg(unix)]
                // SAFETY: signals our own child, not yet reaped.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
                #[cfg(not(unix))]
                let _ = pid;
                Err(std::io::Error::from(std::io::ErrorKind::TimedOut))
            }
        }
    }

    /// Waits for the command to end and collects what it printed.
    pub fn output(self) -> std::io::Result<std::process::Output> {
        #[cfg(target_os = "macos")]
        {
            self.inner.output()
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.inner.wait_with_output()
        }
    }
}

/// Starts `command` through the shell the way a credential command runs:
/// stdin empty, stdout and stderr captured.
///
/// On macOS the child is its own responsible process. A program a Dock or
/// Finder launch of the app starts is otherwise attributed to the app, and
/// the 1Password app refuses `op` on behalf of an app it does not know:
/// `op read` then fails with "No accounts configured for use with 1Password
/// CLI", while the same command typed in a terminal works. The `cfg` lives
/// here and not in `gui/macos`: credential commands run below the GUI, in
/// the sync workers and in `inboxctl-cli`.
pub fn spawn_credential(command: &str) -> std::io::Result<Spawned> {
    #[cfg(target_os = "macos")]
    {
        let inner = disclaimed::spawn_shell(command)?;
        Ok(Spawned { pid: inner.pid(), inner })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let inner = shell(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        Ok(Spawned { pid: inner.id(), inner })
    }
}

/// `posix_spawn` with `responsibility_spawnattrs_setdisclaim`, which
/// `std::process` has no way to ask for. The symbol is private to
/// libSystem, so it is looked up at run time; where it is missing, the
/// child is spawned the ordinary way.
#[cfg(target_os = "macos")]
mod disclaimed {
    use std::ffi::{c_char, c_int, CString};
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::fd::FromRawFd;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{ExitStatus, Output};

    type SetDisclaim = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, c_int) -> c_int;

    fn set_disclaim() -> Option<SetDisclaim> {
        // SAFETY: dlsym with a NUL-terminated name; a non-null answer is
        // the function with the signature libSystem declares for it.
        unsafe {
            let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"responsibility_spawnattrs_setdisclaim".as_ptr());
            (!symbol.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, SetDisclaim>(symbol))
        }
    }

    fn check(code: c_int) -> io::Result<()> {
        if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code)) }
    }

    /// A pipe whose ends close on exec, so a child another thread spawns
    /// at the same moment does not hold the write end open.
    fn pipe() -> io::Result<(File, File)> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors pipe() writes.
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let ends = (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1]));
            for fd in fds {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(ends)
        }
    }

    pub struct Process {
        pid: libc::pid_t,
        stdout: File,
        stderr: File,
    }

    pub fn spawn_shell(command: &str) -> io::Result<Process> {
        use std::os::fd::AsRawFd;

        let args = [c"/bin/sh".to_owned(), c"-c".to_owned(), CString::new(command)?];
        let mut argv: Vec<*mut c_char> = args.iter().map(|arg| arg.as_ptr().cast_mut()).collect();
        argv.push(std::ptr::null_mut());
        let (out_read, out_write) = pipe()?;
        let (err_read, err_write) = pipe()?;

        // SAFETY: the attributes and file actions are initialized before
        // use and destroyed on every path; argv and the environment are
        // NUL-terminated arrays of C strings that outlive the call.
        unsafe {
            let mut attrs: libc::posix_spawnattr_t = std::ptr::null_mut();
            check(libc::posix_spawnattr_init(&mut attrs))?;
            let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
            if let Err(error) = check(libc::posix_spawn_file_actions_init(&mut actions)) {
                libc::posix_spawnattr_destroy(&mut attrs);
                return Err(error);
            }
            let spawned = (|| -> io::Result<libc::pid_t> {
                // Only the three streams below reach the child.
                check(libc::posix_spawnattr_setflags(&mut attrs, libc::POSIX_SPAWN_CLOEXEC_DEFAULT as _))?;
                if let Some(set_disclaim) = set_disclaim() {
                    check(set_disclaim(&mut attrs, 1))?;
                }
                check(libc::posix_spawn_file_actions_addopen(
                    &mut actions,
                    0,
                    c"/dev/null".as_ptr(),
                    libc::O_RDONLY,
                    0,
                ))?;
                check(libc::posix_spawn_file_actions_adddup2(&mut actions, out_write.as_raw_fd(), 1))?;
                check(libc::posix_spawn_file_actions_adddup2(&mut actions, err_write.as_raw_fd(), 2))?;
                let mut pid = 0;
                check(libc::posix_spawn(
                    &mut pid,
                    c"/bin/sh".as_ptr(),
                    &actions,
                    &attrs,
                    argv.as_ptr(),
                    *libc::_NSGetEnviron(),
                ))?;
                Ok(pid)
            })();
            libc::posix_spawn_file_actions_destroy(&mut actions);
            libc::posix_spawnattr_destroy(&mut attrs);
            let pid = spawned?;
            // The child has its copies; the reads end when it closes them.
            drop(out_write);
            drop(err_write);
            Ok(Process { pid, stdout: out_read, stderr: err_read })
        }
    }

    impl Process {
        pub fn pid(&self) -> u32 {
            self.pid as u32
        }

        pub fn output(mut self) -> io::Result<Output> {
            // stderr on its own thread, so a program that fills one pipe
            // while this side reads the other does not block.
            let mut stderr = self.stderr;
            let reading_err = std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = stderr.read_to_end(&mut buffer);
                buffer
            });
            let mut stdout = Vec::new();
            let _ = self.stdout.read_to_end(&mut stdout);
            let stderr = reading_err.join().unwrap_or_default();
            let mut status: c_int = 0;
            loop {
                // SAFETY: waits for this process's own child.
                if unsafe { libc::waitpid(self.pid, &mut status, 0) } >= 0 {
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            Ok(Output { status: ExitStatus::from_raw(status), stdout, stderr })
        }
    }
}

/// Why a run stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The program exited on its own; `status` says how.
    Exited,
    /// The deadline passed and the child was killed.
    TimedOut,
    /// `cancel` answered true and the child was killed.
    Cancelled,
}

/// What one run produced.
#[derive(Debug)]
pub struct Ran {
    /// The exit status, or `None` when the child was killed before exiting.
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub ended: End,
}

impl Ran {
    /// True when the program ran to completion and reported success.
    pub fn success(&self) -> bool {
        self.ended == End::Exited && self.status.is_some_and(|status| status.success())
    }

    /// The first non-empty line the program wrote to stderr.
    ///
    /// A program's own diagnosis is the actionable part; an exit status
    /// alone leaves the reader guessing which half of the setup broke.
    pub fn first_error_line(&self) -> Option<String> {
        String::from_utf8_lossy(&self.stderr)
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().to_string())
    }

    /// Everything the program wrote to stderr, as lines with no blank tail.
    pub fn error_lines(&self) -> Vec<String> {
        let text = String::from_utf8_lossy(&self.stderr);
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        lines
    }
}

/// Runs `cmd`, writes `input` to its stdin, and collects what it printed.
///
/// Gives up at `timeout`, and earlier if `cancel` starts answering true,
/// killing the child either way. `cancel` is how a reader who moves to the
/// next message stops paying for the one they left.
///
/// The three streams each get their own thread. A program that never reads
/// its stdin would otherwise block the writer forever, and one that prints
/// more than a pipe buffer holds would block itself while this thread polls.
pub fn run_with_input(
    mut cmd: Command,
    input: &[u8],
    timeout: Duration,
    cancel: &(dyn Fn() -> bool + Sync),
) -> std::io::Result<Ran> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;

    let mut writing = child.stdin.take().map(|mut stdin| {
        let input = input.to_vec();
        std::thread::spawn(move || {
            // A program that answers without reading closes stdin early.
            // That is a broken pipe here and not a failure: what it printed
            // is still the answer.
            let _ = stdin.write_all(&input);
            let _ = stdin.flush();
        })
    });
    let reading_out = child.stdout.take().map(read_all);
    let reading_err = child.stderr.take().map(read_all);

    let (status, ended) = wait_for(&mut child, timeout, cancel);

    // A shell's descendants can keep the pipes open after the shell dies.
    // Interrupted runs discard output, so don't wait for EOF on those pipes.
    if ended != End::Exited {
        return Ok(Ran { status, stdout: Vec::new(), stderr: Vec::new(), ended });
    }

    if let Some(writer) = writing.take() {
        let _ = writer.join();
    }
    let stdout = reading_out.map(join_read).unwrap_or_default();
    let stderr = reading_err.map(join_read).unwrap_or_default();
    Ok(Ran { status, stdout, stderr, ended })
}

/// Polls `child` until it exits, the deadline passes, or `cancel` answers
/// true, killing it in the last two cases.
fn wait_for(
    child: &mut Child,
    timeout: Duration,
    cancel: &(dyn Fn() -> bool + Sync),
) -> (Option<ExitStatus>, End) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (Some(status), End::Exited),
            // The child is unreachable, so there is nothing left to wait
            // for and nothing left to kill.
            Err(_) => return (None, End::Exited),
            Ok(None) => {}
        }
        let end = if cancel() {
            End::Cancelled
        } else if Instant::now() >= deadline {
            End::TimedOut
        } else {
            std::thread::sleep(POLL);
            continue;
        };
        let _ = child.kill();
        let status = child.wait().ok();
        return (status, end);
    }
}

fn read_all<R: Read + Send + 'static>(mut stream: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stream.read_to_end(&mut buffer);
        buffer
    })
}

fn join_read(handle: std::thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    handle.join().unwrap_or_default()
}

/// Finds the program `name` stands for.
///
/// An absolute path is taken as written, so a program can live anywhere.
/// Anything else names a file in `dir`, which is how a display rule refers
/// to a program the reader keeps with their configuration.
pub fn resolve_program(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = Path::new(name);
    if direct.is_absolute() {
        return direct.is_file().then(|| direct.to_path_buf());
    }
    let candidate = dir.join(name);
    if candidate.is_file() {
        return Some(candidate);
    }
    // Windows decides what is runnable by extension, so a rule naming
    // `github-ci` finds `github-ci.cmd` there the way it finds the bare
    // name on Unix.
    #[cfg(windows)]
    for extension in ["exe", "cmd", "bat"] {
        let candidate = dir.join(format!("{name}.{extension}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// True when `path` is something this platform will run.
///
/// Unix answers from the exec bit, which is the mistake worth catching: a
/// script saved without `chmod +x` is the usual reason a program that looks
/// right does nothing.
pub fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn never() -> impl Fn() -> bool + Sync {
        || false
    }

    #[cfg(unix)]
    #[test]
    fn a_credential_command_answers_with_its_output_and_status() {
        // `cat` reads stdin: an empty one ends it at once.
        let ran = spawn_credential("cat; echo secret; echo complaint >&2; exit 3")
            .and_then(Spawned::output)
            .expect("sh runs");
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "secret\n");
        assert_eq!(String::from_utf8_lossy(&ran.stderr), "complaint\n");
        assert_eq!(ran.status.code(), Some(3));
    }

    /// A credential command waiting on a prompt nobody answers must not
    /// hold the thread that asked for it.
    #[cfg(unix)]
    #[test]
    fn a_credential_command_that_never_ends_is_killed_at_the_deadline() {
        let ran = spawn_credential("exec /bin/sleep 30")
            .and_then(|spawned| spawned.output_within(Duration::from_millis(100)));
        assert_eq!(ran.map(|_| ()).map_err(|error| error.kind()), Err(std::io::ErrorKind::TimedOut));
    }

    /// The 1Password app refuses `op` started on behalf of an app it does
    /// not know. A credential command answers for itself, so `op` works
    /// from the app the way it does from a terminal.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_credential_command_is_its_own_responsible_process() {
        type ResponsibleFor = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;
        // SAFETY: a NUL-terminated name; the symbol has this signature.
        let responsible_for = unsafe {
            let symbol =
                libc::dlsym(libc::RTLD_DEFAULT, c"responsibility_get_pid_responsible_for_pid".as_ptr());
            assert!(!symbol.is_null(), "libSystem has no responsibility lookup");
            std::mem::transmute::<*mut libc::c_void, ResponsibleFor>(symbol)
        };
        // A process started from a terminal is its own responsible process,
        // and so is every child it starts the ordinary way: there the two
        // spawns cannot be told apart. Only where an ordinary child answers
        // to an ancestor, as one the app starts does, is the check made.
        let mut control = Command::new("/bin/sleep").arg("30").spawn().expect("sleep runs");
        let control_pid = control.id() as libc::pid_t;
        // SAFETY: the lookup reads a pid.
        let control_responsible = unsafe { responsible_for(control_pid) };
        let _ = control.kill();
        let _ = control.wait();
        if control_responsible == control_pid {
            eprintln!("skipped: this process tree attributes every child to itself");
            return;
        }

        let spawned = spawn_credential("exec /bin/sleep 30").expect("sh runs");
        let pid = spawned.pid() as libc::pid_t;
        // SAFETY: the lookup reads a pid; the kill targets our own child.
        let responsible = unsafe { responsible_for(pid) };
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let _ = spawned.output();
        assert_eq!(responsible, pid);
    }

    #[cfg(unix)]
    #[test]
    fn input_reaches_the_program_and_output_comes_back() {
        let ran = run_with_input(
            Command::new("cat"),
            b"the message",
            Duration::from_secs(5),
            &never(),
        )
        .expect("cat runs");
        assert!(ran.success());
        assert_eq!(ran.ended, End::Exited);
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "the message");
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_program_keeps_its_status_and_its_complaint() {
        let ran = run_with_input(
            shell("echo boom >&2; exit 3"),
            b"",
            Duration::from_secs(5),
            &never(),
        )
        .expect("sh runs");
        assert!(!ran.success());
        assert_eq!(ran.status.and_then(|status| status.code()), Some(3));
        assert_eq!(ran.first_error_line().as_deref(), Some("boom"));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_never_ends_is_killed_at_the_deadline() {
        let started = Instant::now();
        let ran = run_with_input(
            shell("sleep 30"),
            b"",
            Duration::from_millis(150),
            &never(),
        )
        .expect("sh runs");
        assert_eq!(ran.ended, End::TimedOut);
        assert!(!ran.success());
        // The deadline is what ended it, not the sleep running out.
        assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_run_stops_before_its_deadline() {
        let started = Instant::now();
        let cancel = || true;
        let ran = run_with_input(shell("sleep 30"), b"", Duration::from_secs(30), &cancel)
            .expect("sh runs");
        assert_eq!(ran.ended, End::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(5), "waited {:?}", started.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_ignores_its_stdin_still_answers() {
        // Enough input to outlast a pipe buffer, so a writer that blocked
        // would hang this test.
        let input = vec![b'x'; 1 << 20];
        let ran = run_with_input(shell("echo done"), &input, Duration::from_secs(5), &never())
            .expect("sh runs");
        assert!(ran.success());
        assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "done");
    }

    #[cfg(unix)]
    #[test]
    fn more_output_than_a_pipe_holds_comes_back_whole() {
        let ran = run_with_input(
            shell("head -c 400000 /dev/zero | tr '\\0' 'a'"),
            b"",
            Duration::from_secs(10),
            &never(),
        )
        .expect("sh runs");
        assert!(ran.success());
        assert_eq!(ran.stdout.len(), 400_000);
    }

    #[test]
    fn a_missing_program_resolves_to_nothing() {
        let dir = std::env::temp_dir();
        assert!(resolve_program(&dir, "inboxctl-no-such-program-here").is_none());
        assert!(resolve_program(&dir, "/no/such/absolute/program").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_name_resolves_inside_the_directory_and_a_path_stands_alone() {
        let dir = std::env::temp_dir().join(format!("inboxctl-resolve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let program = dir.join("github-ci");
        std::fs::write(&program, "#!/bin/sh\n").expect("write");

        assert_eq!(resolve_program(&dir, "github-ci"), Some(program.clone()));
        // An absolute path is answered whatever directory it was asked in.
        assert_eq!(resolve_program(Path::new("/"), program.to_str().unwrap()), Some(program.clone()));

        assert!(!is_executable(&program), "not runnable before chmod");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(is_executable(&program), "runnable after chmod");

        std::fs::remove_dir_all(&dir).ok();
    }
}
