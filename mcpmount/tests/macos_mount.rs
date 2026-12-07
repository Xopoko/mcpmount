#![cfg(target_os = "macos")]

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

const ADAPTER: &str = env!("CARGO_BIN_EXE_mcpmount");
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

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
    let output = command_output(&mut cargo, Duration::from_secs(300))?;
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

fn command_output(command: &mut Command, deadline: Duration) -> Result<Output> {
    let name = format!("{command:?}");
    let mut stdout = tempfile::tempfile_in("/tmp")?;
    let mut stderr = tempfile::tempfile_in("/tmp")?;
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()
        .with_context(|| format!("starting {name}"))?;
    let mut status = None;
    if let Err(error) = eventually(deadline, || {
        status = child.try_wait()?;
        Ok(status.is_some())
    }) {
        // SAFETY: the command was started as the leader of its own process group.
        unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
        return match eventually(Duration::from_secs(1), || Ok(child.try_wait()?.is_some())) {
            Ok(()) => Err(error).with_context(|| format!("waiting for {name}")),
            Err(reap) => bail!("waiting for {name}: {error}; reaping child: {reap}"),
        };
    }

    fn read_output(file: &mut File) -> Result<Vec<u8>> {
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    Ok(Output {
        status: status.unwrap(),
        stdout: read_output(&mut stdout)?,
        stderr: read_output(&mut stderr)?,
    })
}

fn run_command(command: &mut Command) -> Result<Output> {
    command_output(command, COMMAND_TIMEOUT)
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
    fn start(work: &Path, existing: bool, case_variant: bool) -> Result<Self> {
        let parent = work.join("parent");
        fs::create_dir(&parent)?;
        let root = parent.join("Mount point");
        if existing {
            fs::create_dir(&root)?;
        }
        let alias = parent.join("mount point");
        let target = if case_variant && alias.is_dir() {
            &alias
        } else {
            &root
        };
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let log = work.join("mount.log");
        let exit_marker = work.join("exited");
        let runtime_base = work.join("runtime");
        fs::create_dir(&runtime_base)?;
        let child = Command::new(ADAPTER)
            .env("TMPDIR", &runtime_base)
            .args(["mount", "stdio://"])
            .arg(target)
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
        run_command(Command::new(self.root.join(path)).args(args))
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

    fn wait_success(&mut self) -> Result<()> {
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
        .with_context(|| self.diagnostic())
    }

    fn wait_clean(&mut self) -> Result<()> {
        self.wait_success()?;
        ensure!(!is_mounted(&self.root)?, "NFS mount remains");
        ensure!(self.runtime_dirs()?.is_empty(), "socket directory remains");
        ensure!(self.exit_marker.is_file(), "fixture did not shut down");
        let processes = run_command(Command::new("/bin/ps").args(["-ax", "-o", "command="]))?;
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
            let _ = run_command(
                Command::new("/bin/kill")
                    .arg("-TERM")
                    .arg(self.child.id().to_string()),
            );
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
    let table = run_command(&mut Command::new("/sbin/mount"))?;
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
fn hung_command_reports_its_name() {
    let error = command_output(
        Command::new("/bin/sleep").arg("60"),
        Duration::from_millis(50),
    )
    .unwrap_err();
    assert!(error.to_string().contains("/bin/sleep"));
    assert!(format!("{error:#}").contains("timed out"));
}

#[test]
fn hung_pipeline_kills_both_children() -> Result<()> {
    let temp = tempfile::tempdir_in("/tmp")?;
    let error = command_output(
        Command::new("/bin/sh").current_dir(temp.path()).args([
            "-ec",
            r#"/bin/sh -c 'echo $$ > left; exec /bin/sleep 10' |
               /bin/sh -c 'echo $$ > right; exec /bin/sleep 10'"#,
        ]),
        Duration::from_secs(2),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("timed out"));
    for side in ["left", "right"] {
        let pid: libc::pid_t = fs::read_to_string(temp.path().join(side))?.trim().parse()?;
        eventually(Duration::from_secs(3), || {
            // SAFETY: signal zero checks for the recorded child without signaling it.
            Ok(unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
        })
        .with_context(|| format!("{side} pipeline child {pid} remains"))?;
    }
    Ok(())
}

#[test]
#[ignore = "requires live NFS mounting on macOS and python3"]
fn mounted_filesystem_and_shutdown() -> Result<()> {
    build_helper()?;
    let wrong_pid =
        run_command(Command::new(ADAPTER).args(["unmount", &std::process::id().to_string()]))?;
    assert!(!wrong_pid.status.success());
    for flag in ["--help", "-h"] {
        let help = run_command(Command::new(ADAPTER).args(["mount", flag]))?;
        assert!(stdout(&help)?.contains("--command PROGRAM"));
    }
    let temp = tempfile::tempdir_in("/tmp")?;
    let work = temp.path().canonicalize()?;
    let link = work.join("link");
    let target = work.join("directory");
    fs::create_dir(&target)?;
    symlink(&target, &link)?;
    let rejected = run_command(
        Command::new(ADAPTER)
            .args(["mount", "stdio://"])
            .arg(&link)
            .args(["--", "/usr/bin/false"]),
    )?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("opening mountpoint directory"));
    assert!(!is_mounted(&target)?);
    fs::write(target.join("keep"), "existing data")?;
    let rejected = run_command(
        Command::new(ADAPTER)
            .args(["mount", "stdio://"])
            .arg(&target)
            .args(["--", "/usr/bin/false"]),
    )?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("is not empty"));
    assert_eq!(fs::read_to_string(target.join("keep"))?, "existing data");
    assert!(!is_mounted(&target)?);

    let restricted = work.join("restricted");
    let rejected = run_command(
        Command::new("/bin/sh")
            .args([
                "-ec",
                r#"umask 0777; exec "$@""#,
                "sh",
                ADAPTER,
                "mount",
                "stdio://",
            ])
            .arg(&restricted)
            .args(["--", "/usr/bin/false"]),
    )?;
    if restricted.exists() {
        fs::remove_dir(&restricted)?;
    }
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("opening mountpoint directory"));

    let replacement = work.join("replace-before-mount");
    fs::create_dir(&replacement)?;
    struct DetachOnDrop<'a>(&'a Path);
    impl Drop for DetachOnDrop<'_> {
        fn drop(&mut self) {
            let _ = force_detach(self.0);
        }
    }
    let _detach = DetachOnDrop(&replacement);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
    let rejected = run_command(
        Command::new(ADAPTER)
            .args(["mount", "stdio://"])
            .arg(&replacement)
            .args([
                "--",
                "/bin/sh",
                "-ec",
                r#"rmdir "$1"; mkdir "$1"; echo keep > "$1/keep"; shift; exec python3 "$@""#,
                "sh",
            ])
            .arg(&replacement)
            .arg(fixture),
    )?;
    assert!(!rejected.status.success());
    assert!(!is_mounted(&replacement)?);
    assert_eq!(fs::read_to_string(replacement.join("keep"))?, "keep\n");

    for (test, existing) in [
        ("pid", false),
        ("interrupt", false),
        ("external", true),
        ("hang", false),
        ("no-search", true),
        ("rename", true),
        ("rename-created", false),
        ("rename-held", true),
        ("case", true),
    ] {
        let dir = work.join(test);
        fs::create_dir(&dir)?;
        let mut mount = RunningMount::start(&dir, existing, test == "case")?;
        match test {
            "pid" => {
                let listing = run_command(Command::new("/bin/ls").args(["-1"]).arg(&mount.root))?;
                assert_eq!(
                    stdout(&listing)?.lines().collect::<Vec<_>>(),
                    ["resources", "search", "skills", "tools"]
                );
                let wide = run_command(
                    Command::new("/bin/ls")
                        .arg("-1")
                        .arg(mount.root.join("resources/foo/wide")),
                )?;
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
                let failed = mount.run("tools/fail", &["{}"])?;
                assert_eq!(failed.status.code(), Some(1));
                assert!(failed.stdout.is_empty());
                assert_eq!(
                    serde_json::from_slice::<Value>(&failed.stderr)?["isError"],
                    true
                );
                let pipeline = run_command(
                    Command::new("/bin/sh")
                        .current_dir(&mount.root)
                        .args(["-ec", r#"./tools/do_stuff '{"foo":19}' | cat"#]),
                )?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&pipeline)?)?,
                    json!({"foo": 19})
                );
                let held = File::open(&mount.root)?;
                stdout(&run_command(
                    Command::new(ADAPTER)
                        .env_remove("TMPDIR")
                        .args(["unmount", &mount.child.id().to_string()]),
                )?)?;
                mount.wait_clean()?;
                drop(held);
                continue;
            }
            "interrupt" => {
                // Holding an FD makes ordinary unmount fail and exercises MNT_FORCE.
                let held = File::open(mount.root.join("search"))?;
                stdout(&run_command(
                    Command::new("/bin/kill").args(["-INT", &mount.child.id().to_string()]),
                )?)?;
                mount.wait_clean()?;
                drop(held);
                continue;
            }
            "no-search" => {
                let parent = mount.root.parent().unwrap().to_owned();
                let permissions = fs::metadata(&parent)?.permissions();
                fs::set_permissions(
                    &parent,
                    fs::Permissions::from_mode(permissions.mode() & !0o111),
                )?;
                let stopped = (|| {
                    stdout(&run_command(
                        Command::new("/bin/kill").args(["-TERM", &mount.child.id().to_string()]),
                    )?)?;
                    mount.wait_success()?;
                    ensure!(!is_mounted(&mount.root)?, "NFS mount remains");
                    Ok::<_, anyhow::Error>(())
                })();
                fs::set_permissions(parent, permissions)?;
                stopped?;
            }
            "rename" | "rename-created" | "rename-held" => {
                let held = (test == "rename-held")
                    .then(|| File::open(&mount.root))
                    .transpose()?;
                let old_root = mount.root.clone();
                let old_parent = old_root.parent().unwrap();
                let parent = dir.join("renamed");
                fs::rename(old_parent, &parent)?;
                mount.root = parent.join(mount.root.file_name().unwrap());
                assert!(is_mounted(&mount.root)?);
                fs::create_dir(old_parent)?;
                fs::create_dir(&old_root)?;
                stdout(&run_command(
                    Command::new("/bin/kill").args(["-INT", &mount.child.id().to_string()]),
                )?)?;
                mount.wait_clean()?;
                assert!(old_root.is_dir(), "replacement mountpoint was removed");
                drop(held);
                continue;
            }
            "hang" => {
                let pid = mount.child.id();
                let root = mount.root.clone();
                let runtime = mount.runtime_dirs()?.pop().unwrap();
                let fixture = mount.exit_marker.clone();
                stdout(&run_command(
                    Command::new("/bin/kill").args(["-STOP", &pid.to_string()]),
                )?)?;
                drop(mount);
                assert!(!is_mounted(&root)?);
                assert!(!runtime.exists());
                assert!(!root.exists());
                eventually(Duration::from_secs(5), || Ok(fixture.is_file()))?;
                let ps = run_command(Command::new("/bin/ps").args(["-p", &pid.to_string()]))?;
                assert!(!ps.status.success(), "daemon process remains");
                continue;
            }
            _ => {
                stdout(&run_command(Command::new("/sbin/umount").arg(&mount.root))?)?;
            }
        }
        mount.wait_clean()?;
    }
    Ok(())
}
