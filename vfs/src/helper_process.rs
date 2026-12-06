use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

const MAX_STDOUT: u64 = 64 * 1024;

pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
}

pub(crate) async fn run(
    program: &Path,
    input: Option<&[u8]>,
    removed_envs: &[String],
    timeout: Duration,
) -> io::Result<Output> {
    let deadline = Instant::now() + timeout;
    let run = run_inner(
        program,
        input,
        removed_envs,
        #[cfg(windows)]
        deadline,
    );
    tokio::time::timeout_at(deadline, run)
        .await
        .map_err(|_| timed_out())?
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "timed out")
}

async fn run_inner(
    program: &Path,
    input: Option<&[u8]>,
    removed_envs: &[String],
    #[cfg(windows)] deadline: Instant,
) -> io::Result<Output> {
    #[cfg(windows)]
    let mut command = {
        let program = program.to_owned();
        let removed_envs = removed_envs.to_vec();
        tokio::task::spawn_blocking(move || {
            crate::stdio::windows::command(program.as_os_str(), &[], &removed_envs)
        })
        .await
        .map_err(|_| io::Error::other("could not resolve program"))?
        .map_err(|error| io::Error::new(error.kind(), "could not resolve program"))?
    };
    #[cfg(unix)]
    let mut command = tokio::process::Command::new(program);
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        // A helper can write credentials or arbitrary amounts of data to stderr.
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for name in removed_envs {
        command.env_remove(name);
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    let (mut child, mut group) = {
        let child = command.process_group(0).spawn()?;
        let group = crate::stdio::process_group::ProcessGroup::new(child.id().expect("child PID"));
        (child, group)
    };
    #[cfg(target_os = "linux")]
    let mut child = command.spawn()?;
    #[cfg(windows)]
    let (mut child, job) = {
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        crate::stdio::windows::job::Job::spawn(&mut command)?
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped stdout");
    let write = async move {
        if let Some(input) = input {
            let mut pipe = stdin.expect("piped stdin");
            async {
                pipe.write_all(input).await?;
                // Tokio's Windows pipe writer can queue the last write.
                pipe.flush().await
            }
            .await
            .map_err(|error| io::Error::new(error.kind(), format!("writing stdin: {error}")))?;
        }
        Ok(())
    };
    let read = async move {
        let mut output = Vec::new();
        stdout.take(MAX_STDOUT + 1).read_to_end(&mut output).await?;
        if output.len() as u64 > MAX_STDOUT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stdout exceeds 64 KiB",
            ));
        }
        Ok(output)
    };
    let wait = async {
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            // Kill descendants before reaping so the group ID cannot be reused.
            group.wait_for_exit().await?;
            group.terminate();
            child.wait().await
        }
        #[cfg(target_os = "linux")]
        {
            child.wait().await
        }
        #[cfg(windows)]
        {
            let status = child.wait().await;
            drop(job);
            status
        }
    };
    let (_, stdout, status) = tokio::try_join!(write, read, wait)?;
    Ok(Output { status, stdout })
}

#[cfg(test)]
pub(crate) fn python_helper(dir: &Path, source: &str) -> std::path::PathBuf {
    let script = dir.join("helper.py");
    #[cfg(unix)]
    {
        use std::io::Write;
        // A separate writer prevents another test's fork from inheriting a
        // writable descriptor to this executable and causing ETXTBSY.
        let mut writer = std::process::Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
            .arg(&script)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(format!("#!/usr/bin/env python3\n{source}").as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success());
        script
    }
    #[cfg(windows)]
    {
        std::fs::write(script, source).unwrap();
        let launcher = dir.join("helper.cmd");
        std::fs::write(
            &launcher,
            "@echo off\r\npy -3.11 \"%~dp0helper.py\"\r\nexit /b %errorlevel%\r\n",
        )
        .unwrap();
        launcher
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn helper_only_inherits_environment_variables_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let program = python_helper(
            dir.path(),
            "import os\nassert 'CARGO_PKG_NAME' not in os.environ\nassert 'CARGO_MANIFEST_DIR' in os.environ\n",
        );
        let output = run(
            &program,
            None,
            &["CARGO_PKG_NAME".into()],
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(output.status.success());
    }

    #[cfg(windows)]
    #[test]
    fn helper_resolution_respects_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let program = python_helper(
            dir.path(),
            "from pathlib import Path\nPath(__file__).with_name('started').touch()\n",
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            let (started, wait_for_start) = tokio::sync::oneshot::channel();
            let (release, wait_for_release) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait_for_release.recv().unwrap();
            });
            wait_for_start.await.unwrap();
            let result = run(&program, None, &[], Duration::from_secs(1)).await;
            release.send(()).unwrap();
            blocker.await.unwrap();
            result
        });
        drop(runtime);
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::TimedOut));
        assert!(!dir.path().join("started").exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn helper_timeout_kills_the_direct_child() {
        let dir = tempfile::tempdir().unwrap();
        let program = python_helper(
            dir.path(),
            "import os, time\nfrom pathlib import Path\nPath(__file__).with_name('pid').write_text(str(os.getpid()))\ntime.sleep(30)\n",
        );
        let result = run(&program, None, &[], Duration::from_secs(1)).await;
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::TimedOut));
        let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                if stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, fields)| fields.starts_with("Z "))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed-out helper is still running");
    }
}
