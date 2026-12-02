use std::{
    ffi::OsStr,
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nix_compat::poll::{PollFd, PollFlags, poll};
use wait_timeout::ChildExt;

#[derive(Debug)]
pub(crate) struct BoundedOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(crate) fn run_bounded<P, I, S>(
    program: P,
    args: I,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<BoundedOutput, String>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_bounded_with_path(program, args, timeout, max_output_bytes, None)
}

/// Override PATH on this subprocess only; never mutate the multithreaded
/// parent's environment when the interactive shell changes toolchains.
pub(crate) fn run_bounded_with_path<P, I, S>(
    program: P,
    args: I,
    timeout: Duration,
    max_output_bytes: usize,
    search_path: Option<&OsStr>,
) -> Result<BoundedOutput, String>
where
    P: AsRef<OsStr>,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let program = program.as_ref();
    let started = Instant::now();
    let mut command = Command::new(program);
    if let Some(path) = search_path {
        command.env("PATH", path);
    }
    command
        .process_group(0)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child =
        retry_text_file_busy(timeout, || command.spawn()).map_err(|error| error.to_string())?;
    let deadline = started + timeout;
    let result = collect_output(&mut child, deadline, max_output_bytes);
    match result {
        Ok(Some(output)) => Ok(output),
        outcome => {
            // A probe can leave descendants holding either output pipe.
            // The child has its own group, and has not been reaped yet.
            if let Ok(pid) = i32::try_from(child.id()) {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            let _ = child.wait_timeout(Duration::from_millis(100));
            match outcome {
                Err(error) => Err(error),
                _ => Err(format!(
                    "{} timed out after {} ms",
                    program.to_string_lossy(),
                    timeout.as_millis()
                )),
            }
        }
    }
}

fn collect_output(
    child: &mut Child,
    deadline: Instant,
    max_bytes: usize,
) -> Result<Option<BoundedOutput>, String> {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    while stdout.is_some() || stderr.is_some() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let timeout_ms = i32::try_from(remaining.as_millis().max(1)).unwrap_or(i32::MAX);
        let interests = PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR;
        let mut descriptors = [
            PollFd::new(stdout.as_ref().map_or(-1, AsRawFd::as_raw_fd), interests),
            PollFd::new(stderr.as_ref().map_or(-1, AsRawFd::as_raw_fd), interests),
        ];
        match poll(&mut descriptors, timeout_ms) {
            Ok(0) | Err(nix_compat::errno::Errno::EINTR) => continue,
            Ok(_) => {}
            Err(error) => return Err(error.to_string()),
        }
        if descriptors[0]
            .revents()
            .is_some_and(|events| !events.is_empty())
        {
            read_pipe(&mut stdout, &mut stdout_bytes, max_bytes)?;
        }
        if descriptors[1]
            .revents()
            .is_some_and(|events| !events.is_empty())
        {
            read_pipe(&mut stderr, &mut stderr_bytes, max_bytes)?;
        }
    }
    let status = child
        .wait_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|error| error.to_string())?;
    Ok(status.map(|status| BoundedOutput {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    }))
}

fn read_pipe(
    reader: &mut Option<impl Read>,
    bytes: &mut Vec<u8>,
    limit: usize,
) -> Result<(), String> {
    let Some(pipe) = reader else {
        return Ok(());
    };
    let mut buffer = [0; 8192];
    match pipe.read(&mut buffer) {
        Ok(0) => *reader = None,
        Ok(count) if count <= limit.saturating_sub(bytes.len()) => {
            bytes.extend_from_slice(&buffer[..count]);
        }
        Ok(_) => return Err(format!("probe output exceeded {limit} bytes")),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
        Err(error) => return Err(error.to_string()),
    }
    Ok(())
}

fn retry_text_file_busy<T>(
    timeout: Duration,
    mut spawn: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let started = Instant::now();
    loop {
        match spawn() {
            // A concurrent fork can briefly retain a writable descriptor for
            // a freshly staged executable until exec closes CLOEXEC files.
            // Linux rejects execution with ETXTBSY during that window. Retry
            // only this transient condition, within the original probe budget.
            Err(error)
                if error.raw_os_error() == Some(nix::errno::Errno::ETXTBSY as i32)
                    && started.elapsed() < timeout =>
            {
                thread::sleep(
                    Duration::from_millis(5).min(timeout.saturating_sub(started.elapsed())),
                );
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_text_file_busy_but_not_other_spawn_errors() {
        let mut attempts = 0;
        let value = retry_text_file_busy(Duration::from_secs(1), || {
            attempts += 1;
            if attempts < 3 {
                Err(io::Error::from_raw_os_error(
                    nix::errno::Errno::ETXTBSY as i32,
                ))
            } else {
                Ok(42)
            }
        })
        .expect("transient writable descriptor closed");
        assert_eq!(value, 42);
        assert_eq!(attempts, 3);

        attempts = 0;
        let error = retry_text_file_busy(Duration::from_secs(1), || {
            attempts += 1;
            Err::<(), _>(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .expect_err("permanent errors must fail immediately");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn persistent_text_file_busy_exhausts_the_probe_budget() {
        let started = Instant::now();
        let timeout = Duration::from_millis(20);
        let error = retry_text_file_busy(timeout, || {
            Err::<(), _>(io::Error::from_raw_os_error(
                nix::errno::Errno::ETXTBSY as i32,
            ))
        })
        .expect_err("busy executable must not retry forever");
        assert_eq!(
            error.raw_os_error(),
            Some(nix::errno::Errno::ETXTBSY as i32)
        );
        assert!(started.elapsed() >= timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn timeout_covers_pipes_inherited_by_a_descendant() {
        let started = Instant::now();
        let error = run_bounded(
            "/bin/sh",
            ["-c", "sleep 5 & printf ready"],
            Duration::from_millis(100),
            64,
        )
        .expect_err("descendant must not extend the timeout");
        assert!(error.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn captures_output_and_enforces_timeout() {
        let output = run_bounded("printf", ["bounded"], Duration::from_millis(250), 64)
            .expect("printf probe");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"bounded");

        let error = run_bounded("sleep", ["1"], Duration::from_millis(10), 64)
            .expect_err("sleep should time out");
        assert!(error.contains("timed out"));
    }
}
