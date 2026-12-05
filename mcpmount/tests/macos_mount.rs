#![cfg(target_os = "macos")]

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

const ADAPTER: &str = env!("CARGO_BIN_EXE_mcpmount");

fn build_helper() -> Result<()> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut cargo = Command::new(env!("CARGO"));
    cargo.current_dir(repo).args([
        "build",
        "--locked",
        "-p",
        "mcpfs",
        "--message-format=json-render-diagnostics",
    ]);
    if !cfg!(debug_assertions) {
        cargo.arg("--release");
    }
    let output = cargo.output()?;
    let built = stdout(&output)?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["target"]["name"] == "mcpfs")
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .context("cargo reported no mcpfs executable")?;
    let helper = Path::new(ADAPTER).with_file_name("mcpfs");
    if built.canonicalize()? != helper.canonicalize().unwrap_or_else(|_| helper.clone()) {
        let temp = tempfile::NamedTempFile::new_in(helper.parent().unwrap())?;
        fs::copy(built, temp.path())?;
        temp.persist(helper)?;
    }
    Ok(())
}

fn stdout(output: &Output) -> Result<&str> {
    ensure!(
        output.status.success(),
        "{}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(std::str::from_utf8(&output.stdout)?)
}

fn eventually(timeout: Duration, mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
    let start = Instant::now();
    loop {
        if ready()? {
            return Ok(());
        }
        ensure!(start.elapsed() < timeout, "timed out after {timeout:?}");
        thread::sleep(Duration::from_millis(25));
    }
}

struct RunningMount {
    child: Child,
    root: PathBuf,
    log: PathBuf,
    exit_marker: PathBuf,
    runtime_base: PathBuf,
    created: bool,
}

impl RunningMount {
    fn start(work: &Path, existing: bool) -> Result<Self> {
        let root = work.join("mount point");
        if existing {
            fs::create_dir(&root)?;
        }
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let log = work.join("mount.log");
        let exit_marker = work.join("exited");
        let runtime_base = work.join("runtime");
        fs::create_dir(&runtime_base)?;
        let child = Command::new(ADAPTER)
            .env("TMPDIR", &runtime_base)
            .args(["mount", "stdio://"])
            .arg(&root)
            .args(["--", "python3"])
            .arg(fixture)
            .args(["--wide-directory", "--exit-marker"])
            .arg(&exit_marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log)?)
            .spawn()?;
        let mut mount = Self {
            child,
            root,
            log,
            exit_marker,
            runtime_base,
            created: !existing,
        };
        eventually(Duration::from_secs(30), || {
            if let Some(status) = mount.child.try_wait()? {
                bail!("mount exited with {status}: {}", mount.diagnostic());
            }
            Ok(mount.diagnostic().contains(" (PID "))
        })
        .with_context(|| mount.diagnostic())?;
        let runtime = mount.runtime_dirs()?;
        ensure!(
            runtime.len() == 1,
            "expected one runtime directory: {runtime:?}"
        );
        ensure!(
            runtime[0].join("nfs.sock").exists() && runtime[0].join("control.sock").exists(),
            "missing mount sockets"
        );
        assert_eq!(
            fs::metadata(&runtime[0])?.permissions().mode() & 0o777,
            0o700
        );
        for socket in ["nfs.sock", "control.sock"] {
            assert_eq!(
                fs::metadata(runtime[0].join(socket))?.permissions().mode() & 0o777,
                0o600
            );
        }
        Ok(mount)
    }

    fn diagnostic(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn run(&self, path: &str, args: &[&str]) -> Result<Output> {
        Ok(Command::new(self.root.join(path))
            .args(args)
            .stdin(Stdio::null())
            .output()?)
    }

    fn runtime_dirs(&self) -> Result<Vec<PathBuf>> {
        let prefix = format!("mcpmount-{}.", self.child.id());
        Ok(fs::read_dir(&self.runtime_base)?
            .filter_map(|entry| {
                entry
                    .ok()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            })
            .map(|entry| entry.path())
            .collect())
    }

    fn wait_clean(&mut self) -> Result<()> {
        eventually(Duration::from_secs(15), || {
            let Some(status) = self.child.try_wait()? else {
                return Ok(false);
            };
            ensure!(
                status.success(),
                "daemon exited with {status}: {}",
                self.diagnostic()
            );
            Ok(true)
        })
        .with_context(|| self.diagnostic())?;
        ensure!(!is_mounted(&self.root)?, "NFS mount remains");
        ensure!(self.runtime_dirs()?.is_empty(), "socket directory remains");
        ensure!(self.exit_marker.is_file(), "fixture did not shut down");
        let processes = Command::new("/bin/ps")
            .args(["-ax", "-o", "command="])
            .output()?;
        ensure!(
            !stdout(&processes)?.contains(self.exit_marker.to_str().unwrap()),
            "fixture process remains"
        );
        if self.created {
            ensure!(!self.root.exists(), "created mountpoint remains");
        } else {
            ensure!(
                self.root.read_dir()?.next().is_none(),
                "original mountpoint changed"
            );
        }
        Ok(())
    }
}

impl Drop for RunningMount {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_some())
            && is_mounted(&self.root).is_ok_and(|mounted| !mounted)
            && self.runtime_dirs().is_ok_and(|dirs| dirs.is_empty())
        {
            return;
        }
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = Command::new("/bin/kill")
                .arg("-TERM")
                .arg(self.child.id().to_string())
                .status();
            if eventually(Duration::from_secs(3), || {
                Ok(self.child.try_wait()?.is_some())
            })
            .is_err()
            {
                let _ = self.child.kill();
                let _ = eventually(Duration::from_secs(3), || {
                    Ok(self.child.try_wait()?.is_some())
                });
            }
        }
        let _ = force_detach(&self.root);
        if let Ok(dirs) = self.runtime_dirs() {
            for dir in dirs {
                let _ = fs::remove_file(dir.join("nfs.sock"));
                let _ = fs::remove_file(dir.join("control.sock"));
                let _ = fs::remove_dir(dir);
            }
        }
        if self.created && is_mounted(&self.root).is_ok_and(|mounted| !mounted) {
            let _ = fs::remove_dir(&self.root);
        }
    }
}

fn is_mounted(path: &Path) -> Result<bool> {
    let table = Command::new("/sbin/mount").output()?;
    let target = format!(" on {} (", path.display());
    Ok(stdout(&table)?.lines().any(|entry| entry.contains(&target)))
}

fn force_detach(path: &Path) -> Result<()> {
    for _ in 0..2 {
        if !is_mounted(path)? {
            return Ok(());
        }
        let mut child = Command::new("/sbin/umount")
            .arg("-f")
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if eventually(Duration::from_secs(4), || Ok(child.try_wait()?.is_some())).is_err() {
            let _ = child.kill();
            let _ = eventually(Duration::from_secs(1), || Ok(child.try_wait()?.is_some()));
        }
    }
    // Darwin may still detach a dead soft mount after the helper has returned.
    eventually(Duration::from_secs(25), || Ok(!is_mounted(path)?))
}

#[test]
#[ignore = "requires live NFS mounting on macOS and python3"]
fn mounted_filesystem_and_shutdown() -> Result<()> {
    build_helper()?;
    let wrong_pid = Command::new(ADAPTER)
        .args(["unmount", &std::process::id().to_string()])
        .output()?;
    assert!(!wrong_pid.status.success());
    for flag in ["--help", "-h"] {
        let help = Command::new(ADAPTER).args(["mount", flag]).output()?;
        assert!(stdout(&help)?.contains("--command PROGRAM"));
    }
    let temp = tempfile::tempdir_in("/tmp")?;
    let work = temp.path().canonicalize()?;
    for (test, existing) in [
        ("pid", false),
        ("interrupt", false),
        ("external", true),
        ("hang", false),
    ] {
        let dir = work.join(test);
        fs::create_dir(&dir)?;
        let mut mount = RunningMount::start(&dir, existing)?;
        match test {
            "pid" => {
                let listing = Command::new("/bin/ls")
                    .arg("-1")
                    .arg(&mount.root)
                    .output()?;
                assert_eq!(
                    stdout(&listing)?.lines().collect::<Vec<_>>(),
                    ["resources", "search", "skills", "tools"]
                );
                let wide = Command::new("/bin/ls")
                    .arg("-1")
                    .arg(mount.root.join("resources/foo/wide"))
                    .output()?;
                let wide = stdout(&wide)?.lines().collect::<Vec<_>>();
                assert_eq!(wide.len(), 520);
                assert!(wide[0].starts_with("entry_0000_") && wide[519].starts_with("entry_0519_"));
                assert_eq!(
                    fs::read_dir(mount.root.join("resources/foo/wide"))?
                        .collect::<std::io::Result<Vec<_>>>()?
                        .len(),
                    520
                );
                let resource = mount.root.join("resources/foo/a/b/c");
                assert_eq!(fs::read_to_string(resource)?, "foo://a/b/c\n");
                assert!(File::create(mount.root.join("new")).is_err());
                let flags = mount.run(
                    "tools/do_stuff",
                    &["--value", "shell 'words'", "--foo=7", "--enabled"],
                )?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&flags)?)?,
                    json!({"value":"shell 'words'","foo":7,"enabled":true})
                );
                let args = mount.run("tools/do_stuff", &[r#"{"foo":17}"#])?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&args)?)?,
                    json!({"foo":17})
                );
                let value = "lookup input ".repeat(100);
                let chunked = mount.run("tools/do_stuff", &["--value", &value])?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&chunked)?)?,
                    json!({"value": value})
                );
                assert!(stdout(&mount.run("tools/do_stuff", &["--help"])?)?.contains("SYNOPSIS"));
                assert_eq!(
                    mount.run("tools/do_stuff", &["--help=bad"])?.status.code(),
                    Some(2)
                );
                assert_eq!(
                    stdout(&mount.run("search", &["--tools", "do_stuff"])?)?,
                    "tools/do_stuff\n"
                );
                assert_eq!(mount.run("tools/fail", &["{}"])?.status.code(), Some(1));
                let pipeline = Command::new("/bin/sh")
                    .current_dir(&mount.root)
                    .args(["-ec", r#"./tools/do_stuff '{"foo":19}' | cat"#])
                    .output()?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&pipeline)?)?,
                    json!({"foo": 19})
                );
                stdout(
                    &Command::new(ADAPTER)
                        .env_remove("TMPDIR")
                        .args(["unmount", &mount.child.id().to_string()])
                        .output()?,
                )?;
            }
            "interrupt" => {
                // Holding an FD makes ordinary umount fail and exercises the forced fallback.
                let held = File::open(mount.root.join("search"))?;
                stdout(
                    &Command::new("/bin/kill")
                        .args(["-INT", &mount.child.id().to_string()])
                        .output()?,
                )?;
                mount.wait_clean()?;
                drop(held);
                continue;
            }
            "hang" => {
                let pid = mount.child.id();
                let root = mount.root.clone();
                let runtime = mount.runtime_dirs()?.pop().unwrap();
                let fixture = mount.exit_marker.clone();
                stdout(
                    &Command::new("/bin/kill")
                        .args(["-STOP", &pid.to_string()])
                        .output()?,
                )?;
                drop(mount);
                assert!(!is_mounted(&root)?);
                assert!(!runtime.exists());
                assert!(!root.exists());
                eventually(Duration::from_secs(5), || Ok(fixture.is_file()))?;
                let ps = Command::new("/bin/ps")
                    .args(["-p", &pid.to_string()])
                    .output()?;
                assert!(!ps.status.success(), "daemon process remains");
                continue;
            }
            _ => {
                stdout(&Command::new("/sbin/umount").arg(&mount.root).output()?)?;
            }
        }
        mount.wait_clean()?;
    }
    Ok(())
}
