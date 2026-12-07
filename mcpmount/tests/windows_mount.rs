#![cfg(windows)]

#[path = "windows_mount/regressions.rs"]
mod regressions;

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, GetLogicalDrives, WRITE_DAC};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const ADAPTER: &str = env!("CARGO_BIN_EXE_mcpmount");
const BASH: &str = r"C:\Program Files\Git\bin\bash.exe";
static VOLUME_TEST: Mutex<()> = Mutex::new(());

/// Builds `mcpfs.exe` once per run and puts it next to the adapter. Every
/// mount needs it, and a clean target directory does not have it yet.
fn shim() -> Result<()> {
    static BUILT: OnceLock<Result<(), String>> = OnceLock::new();
    BUILT
        .get_or_init(|| build_shim().map_err(|error| format!("{error:#}")))
        .clone()
        .map_err(anyhow::Error::msg)
}

/// The nested build cannot see the outer `--target`, `--target-dir` or
/// `--profile`, so it may land elsewhere; the shim is then copied.
fn build_shim() -> Result<()> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut cargo = command(env!("CARGO"));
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
    let shim = Path::new(ADAPTER).with_file_name("mcpfs.exe");
    // Compare contents: the shim may be the built file itself, a hard link to
    // it, or a copy that a parallel run with the same target directory made.
    // Replace the directory entry instead of writing through it, so a Cargo
    // artifact hard-linked from deps\ keeps its contents.
    let fresh = fs::read(&built)?;
    if fs::read(&shim).ok().as_ref() != Some(&fresh) {
        let temp = shim.with_extension(format!("exe.{}", std::process::id()));
        fs::write(&temp, &fresh).with_context(|| format!("write {}", temp.display()))?;
        fs::rename(&temp, &shim).with_context(|| format!("replace {}", shim.display()))?;
    }
    Ok(())
}

fn command(program: impl AsRef<Path>) -> Command {
    let mut command = Command::new(program.as_ref());
    command.creation_flags(CREATE_NO_WINDOW);
    command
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
    log: PathBuf,
}

impl RunningMount {
    fn start(root: &Path, work: &Path, timeout: Option<&str>, fixture: &Path) -> Result<Self> {
        Self::start_with_options(root, work, timeout, fixture, &[])
    }

    fn start_with_options(
        root: &Path,
        work: &Path,
        timeout: Option<&str>,
        fixture: &Path,
        options: &[&str],
    ) -> Result<Self> {
        let log = work.join("mount.log");
        let mut launch = command(ADAPTER);
        launch.arg("mount");
        if let Some(timeout) = timeout {
            launch.args(["--request-timeout", timeout]);
        }
        let child = launch
            .arg("stdio://")
            .arg(root)
            .args(options)
            .args(["--", "py", "-3.11", "-X", "utf8"])
            .arg(fixture)
            .arg("--request-log")
            .arg(work.join("requests.log"))
            .arg("--wide-directory")
            .arg("--hold-tool")
            .arg(work)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log)?)
            .spawn()?;
        let mut mount = Self { child, log };
        mount.wait_ready(root)?;
        Ok(mount)
    }

    fn wait_ready(&mut self, root: &Path) -> Result<()> {
        let search = root.join("search.exe");
        eventually(Duration::from_secs(30), || {
            if let Some(status) = self.child.try_wait()? {
                bail!("mount exited with {status}: {}", self.diagnostic());
            }
            Ok(search.is_file())
        })
        .with_context(|| self.diagnostic())
    }

    fn diagnostic(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn stop(&mut self) -> Result<()> {
        let id = self.child.id().to_string();
        let output = command(ADAPTER).args(["unmount", &id]).output()?;
        stdout(&output)?;
        eventually(Duration::from_secs(10), || match self.child.try_wait()? {
            Some(result) => {
                ensure!(
                    result.success(),
                    "unmount exited with {result}: {}",
                    self.diagnostic()
                );
                Ok(true)
            }
            None => Ok(false),
        })
    }
}

impl Drop for RunningMount {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_none()) && self.stop().is_err() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn list(root: &Path) -> Result<Vec<String>> {
    fs::read_dir(root)?
        .map(|entry| Ok(entry?.file_name().into_string().unwrap()))
        .collect()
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

fn json_output(output: &Output) -> Result<Value> {
    Ok(serde_json::from_str(stdout(output)?)?)
}

fn powershell(root: &Path, script: &str) -> Result<Output> {
    let output = command("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference = 'Stop'; Set-Location -LiteralPath $env:MCPFS_TEST_ROOT; & ([scriptblock]::Create($env:MCPFS_TEST_SCRIPT)); exit $LASTEXITCODE"])
        .env("MCPFS_TEST_ROOT", root)
        .env("MCPFS_TEST_SCRIPT", script)
        .output()?;
    Ok(output)
}

fn bash(root: &Path, script: &str) -> Result<Output> {
    let output = command(BASH)
        .args(["-lc", &format!(r#"cd -- "$MCPFS_TEST_ROOT" && {script}"#)])
        .env("MCPFS_TEST_ROOT", root.to_string_lossy().replace('\\', "/"))
        .output()?;
    Ok(output)
}

fn check_shells(root: &Path) -> Result<()> {
    let powershell_named = powershell(
        root,
        r#".\tools\Do_Stuff --value 'power shell' --foo 7 --enabled"#,
    )?;
    let bash_named = bash(
        root,
        "./tools/do_stuff --value 'git bash' --foo 8 --enabled",
    )?;
    assert_eq!(
        json_output(&powershell_named)?,
        json!({"value":"power shell","foo":7,"enabled":true})
    );
    assert_eq!(
        json_output(&bash_named)?,
        json!({"value":"git bash","foo":8,"enabled":true})
    );

    // Windows PowerShell 5.1 needs backslashes on quotes passed to native argv.
    let powershell_json = powershell(root, r#".\tools\do_stuff '{\"foo\":17}'"#)?;
    let bash_json = bash(root, r#"./tools/do_stuff '{"foo":18}'"#)?;
    assert_eq!(json_output(&powershell_json)?, json!({"foo":17}));
    assert_eq!(json_output(&bash_json)?, json!({"foo":18}));

    let powershell_stdin = powershell(root, r#"'{"foo":19}' | .\tools\do_stuff --pretty"#)?;
    let bash_stdin = bash(
        root,
        r#"printf '%s\n' '{"foo":20}' | ./tools/do_stuff --pretty"#,
    )?;
    for (output, count) in [(&powershell_stdin, 19), (&bash_stdin, 20)] {
        assert_eq!(json_output(output)?, json!({"foo":count}));
        assert!(
            stdout(output)?
                .lines()
                .any(|line| line.starts_with("  \"foo\""))
        );
    }

    for output in [
        powershell(root, r#".\tools\do_stuff --help"#)?,
        bash(root, "./tools/do_stuff --help")?,
    ] {
        assert!(stdout(&output)?.contains("An item count."));
    }
    for output in [
        powershell(root, r#".\tools\fail --value error"#)?,
        bash(root, "./tools/fail --value error")?,
    ] {
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr)?;
        assert_eq!(error["isError"], true);
    }
    for output in [
        powershell(root, r#".\search.exe --tools 'bad/tool'"#)?,
        bash(root, "./search.exe --tools 'bad/tool'")?,
    ] {
        assert_eq!(stdout(&output)?.trim(), "tools/bad%2Ftool.exe");
    }
    Ok(())
}

fn check_console_output(root: &Path, work: &Path) -> Result<()> {
    let receipt = work.join("console-cp.txt");
    let script = r#"
        $ErrorActionPreference = 'Stop'
        $consoleCommand = '/d /s /c "chcp 866 >nul && "%MCPFS_TEST_ROOT%tools\do_stuff.exe" --help && chcp >"%MCPFS_TEST_CONSOLE_FILE%""'
        $consoleProcess = Start-Process -FilePath "$env:SystemRoot\System32\cmd.exe" -ArgumentList $consoleCommand -WindowStyle Hidden -Wait -PassThru
        exit $consoleProcess.ExitCode
    "#;
    let output = command("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("MCPFS_TEST_ROOT", root)
        .env("MCPFS_TEST_CONSOLE_FILE", &receipt)
        .output()?;
    stdout(&output)?;
    let bytes = fs::read(receipt)?;
    let code_page = String::from_utf8_lossy(&bytes);
    assert!(code_page.trim_end().ends_with("866"), "{code_page}");

    let output = command(root.join("tools/lookup.exe"))
        .args(["--value", "Żółć 雪 🧊"])
        .output()?;
    assert_eq!(stdout(&output)?, "{\"value\":\"Żółć 雪 🧊\"}\n");
    Ok(())
}

fn check_files(root: &Path, work: &Path) -> Result<()> {
    assert_eq!(list(root)?, ["resources", "search.exe", "skills", "tools"]);
    assert_eq!(
        list(&root.join("tools"))?,
        [
            "bad%2Ftool.exe",
            "do_stuff.exe",
            "fail.exe",
            "lookup.exe",
            "result_format.exe",
            "rpc_error.exe"
        ]
    );
    assert!(root.join("resources/foo/a/%2E%2E").is_dir());
    assert!(root.join("skills/org/demo/SKILL.md").is_file());
    let wide: Vec<_> = (0..520)
        .map(|n| format!("entry_{n:04}_{}", "x".repeat(72)))
        .collect();
    assert_eq!(list(&root.join("resources/foo/wide"))?, wide);

    let resource = root.join("resources/foo/a/b/c");
    assert_eq!(resource.metadata()?.len(), 0);
    let attributes = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(&resource)?;
    assert_eq!(attributes.metadata()?.len(), 0);
    assert!(
        !fs::read_to_string(work.join("requests.log"))?
            .lines()
            .any(|line| line == "resources/read")
    );
    assert_eq!(fs::read_to_string(&resource)?, "foo://a/b/c\n");
    assert_eq!(attributes.metadata()?.len(), "foo://a/b/c\n".len() as u64);
    assert_eq!(
        fs::read_to_string(root.join("skills/org/demo/SKILL.md"))?,
        "---\nname: demo\ndescription: Fixture skill\n---\n# Demo\n"
    );
    let changing = root.join("resources/cache/fixture/zero");
    let mut first = File::open(&changing)?;
    let mut second = File::open(&changing)?;
    let (mut original, mut newer) = (String::new(), String::new());
    first.read_to_string(&mut original)?;
    second.read_to_string(&mut newer)?;
    assert_ne!(original, newer);

    let new_file = root.join("cannot-write.txt");
    assert!(fs::write(&new_file, "read-only").is_err());
    assert!(!new_file.exists());
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    let mut handle = OpenOptions::new()
        .access_mode(MAXIMUM_ALLOWED)
        .open(&resource)?;
    let mut bytes = String::new();
    handle.read_to_string(&mut bytes)?;
    assert_eq!(bytes, "foo://a/b/c\n");
    assert!(
        OpenOptions::new()
            .access_mode(WRITE_DAC)
            .open(&resource)
            .is_err()
    );
    assert!(OpenOptions::new().write(true).open(&resource).is_err());
    let tool = root.join("tools/lookup.exe");
    assert!(
        OpenOptions::new()
            .access_mode(WRITE_DAC)
            .open(&tool)
            .is_err()
    );
    assert!(OpenOptions::new().write(true).open(&tool).is_err());
    assert_eq!(
        json_output(
            &command("cmd.exe")
                .current_dir(root)
                .args([r"/d", "/c", r"tools\lookup.exe", "--foo", "4"])
                .output()?
        )?,
        json!({"foo":4})
    );
    Ok(())
}

fn check_listings(root: &Path, work: &Path) -> Result<()> {
    let request_count = || -> Result<usize> {
        Ok(fs::read_to_string(work.join("requests.log"))?
            .lines()
            .filter(|line| *line == "resources/read")
            .count())
    };
    let before = request_count()?;
    for script in [
        "ls -l resources/cache/fixture/zero",
        "ls -lR resources skills",
        "stat resources/cache/fixture/zero",
        "find resources skills -type f",
    ] {
        stdout(&bash(root, script)?)?;
        assert_eq!(before, request_count()?, "{script}");
    }
    stdout(&powershell(
        root,
        "Get-ChildItem -Recurse resources,skills | Out-Null",
    )?)?;
    assert_eq!(before, request_count()?);

    assert_eq!(
        stdout(&bash(root, "cat resources/foo/a/b/~value")?)?,
        "foo://a/b\n"
    );
    for (number, template) in [
        (0, "[Console]::Write((Get-Content -Raw {path}))"),
        (
            1,
            "[Console]::Write([Text.Encoding]::UTF8.GetString([IO.File]::ReadAllBytes((Resolve-Path {path}).Path)))",
        ),
        (
            2,
            "py -3.11 -X utf8 -c 'import sys; sys.stdout.buffer.write(open(sys.argv[1], bytes([114, 98]).decode()).read())' (Resolve-Path {path}).Path",
        ),
    ] {
        let entry = format!("entry_{number:04}_{}", "x".repeat(72));
        let resource = format!("resources/foo/wide/{entry}");
        assert_eq!(root.join(&resource).metadata()?.len(), 0);
        let script = template.replace("{path}", &resource);
        assert_eq!(
            stdout(&powershell(root, &script)?)?,
            format!("foo://wide/{entry}\n"),
            "{script}"
        );
    }
    assert!(request_count()? > before);
    Ok(())
}

fn check_timeout(root: &Path, work: &Path, extended: bool) -> Result<()> {
    let child = command(root.join("tools/do_stuff.exe"))
        .args(["--foo", "29"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    eventually(Duration::from_secs(10), || {
        Ok(work.join("started").exists())
    })?;
    if extended {
        thread::sleep(Duration::from_secs(6));
        File::create(work.join("release"))?;
    }
    let output = child.wait_with_output()?;
    if extended {
        assert_eq!(json_output(&output)?, json!({"foo":29}));
    } else {
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr)?;
        assert!(
            error.to_string().to_ascii_lowercase().contains("timeout"),
            "{error}"
        );
        File::create(work.join("release"))?;
    }
    Ok(())
}

#[test]
#[ignore = "requires a WinFsp installation"]
fn mounted_tool_exits_on_volume_loss() -> Result<()> {
    shim()?;
    let _guard = VOLUME_TEST
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let fixture = repo.join("tests/mcp_server.py");
    let work = tempfile::tempdir()?;
    for (root, forced) in [
        (free_drive()?, false),
        (free_drive()?, true),
        (work.path().join("graceful"), false),
        (work.path().join("forced"), true),
    ] {
        let session = tempfile::tempdir_in(work.path())?;
        let mut mount = RunningMount::start(&root, session.path(), Some("30"), &fixture)?;
        let mut invocation = command(root.join("tools/do_stuff.exe"))
            .args(["--foo", "40"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let result = (|| {
            eventually(Duration::from_secs(10), || {
                Ok(session.path().join("started").exists())
            })?;
            if forced {
                mount.child.kill()?;
                mount.child.wait()?;
            } else {
                mount.stop()?;
            }
            eventually(Duration::from_secs(8), || {
                Ok(invocation.try_wait()?.is_some())
            })
        })();
        if result.is_err() {
            let _ = invocation.kill();
        }
        let output = invocation.wait_with_output()?;
        result
            .with_context(|| format!("tool output: {}", String::from_utf8_lossy(&output.stderr)))?;
        assert_eq!(
            output.status.code(),
            Some(1),
            "volume {root:?}, forced={forced}, stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(
            diagnostic.starts_with("mcpfs: ") && diagnostic.contains("mounted tool"),
            "{diagnostic}"
        );
        eventually(Duration::from_secs(5), || Ok(!root.exists()))?;
    }
    Ok(())
}

fn free_drive() -> Result<PathBuf> {
    // The returned mask has one bit per drive letter (bit 0 = A).
    let drives = unsafe { GetLogicalDrives() };
    ensure!(drives != 0, "could not query the drive letters");
    let letter = ('M'..='Z')
        .find(|letter| drives & (1 << (*letter as u8 - b'A')) == 0)
        .context("no free drive letter M: through Z:")?;
    Ok(PathBuf::from(format!("{letter}:\\")))
}

#[test]
#[ignore = "requires a WinFsp installation"]
fn shutdown_during_discovery_and_on_broken_stderr() -> Result<()> {
    shim()?;
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let fixture = repo.join("tests/mcp_server.py");
    for stop_during_discovery in [true, false] {
        let session = tempfile::tempdir()?;
        let root = session.path().join("mount");
        let started = session.path().join("discovering");
        let exited = session.path().join("server-exit");
        let mut launch = command(ADAPTER);
        launch
            .args(["mount", "stdio://"])
            .arg(&root)
            .args(["--", "py", "-3.11", "-X", "utf8"])
            .arg(&fixture)
            .arg("--exit-marker")
            .arg(&exited);
        if stop_during_discovery {
            launch.arg("--hold-discovery").arg(&started);
        }
        let child = launch
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut mount = RunningMount {
            child,
            log: session.path().join("mount.log"),
        };
        if stop_during_discovery {
            eventually(Duration::from_secs(8), || Ok(started.exists()))?;
            let stop = Instant::now();
            mount.stop()?;
            assert!(stop.elapsed() < Duration::from_secs(2));
        } else {
            drop(mount.child.stderr.take());
            eventually(Duration::from_secs(8), || {
                Ok(mount.child.try_wait()?.is_some())
            })?;
            assert_eq!(mount.child.wait()?.code(), Some(1));
        }
        assert!(exited.exists(), "MCP server did not see session shutdown");
        assert!(!root.exists(), "mount remained published after shutdown");
    }
    Ok(())
}

#[test]
#[ignore = "checks Windows process identity on the live stop channel"]
fn unmount_rejects_an_endpoint_owned_by_a_different_pid() -> Result<()> {
    shim()?;
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;

    let pid = std::process::id();
    let mut session = 0;
    assert_ne!(unsafe { ProcessIdToSessionId(pid, &mut session) }, 0);
    let wrong_pid = pid + 1;
    let path = format!(r"\\.\pipe\mcpmount-stop-{session}-{wrong_pid}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _peer =
        runtime.block_on(async { ServerOptions::new().first_pipe_instance(true).create(path) })?;
    let response = command(ADAPTER)
        .args(["unmount", &wrong_pid.to_string()])
        .output()?;
    assert_eq!(response.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&response.stderr).contains("does not belong"));
    Ok(())
}

#[test]
#[ignore = "requires a WinFsp installation and a free drive letter"]
fn mounted_filesystem() -> Result<()> {
    shim()?;
    let _guard = VOLUME_TEST
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let fixture = repo.join("tests/mcp_server.py");
    let work = tempfile::tempdir()?;
    let directory = work.path().join("directory mount");
    let drive = free_drive()?;
    for (root, timeout) in [(&drive, None), (&directory, Some("30"))] {
        let session = tempfile::tempdir_in(work.path())?;
        let mut mount = RunningMount::start(root, session.path(), timeout, &fixture)?;
        check_files(root, session.path())
            .with_context(|| format!("checking files at {}", root.display()))?;
        check_listings(root, session.path())?;
        check_timeout(root, session.path(), timeout.is_some())?;
        check_shells(root).with_context(|| format!("checking shells at {}", root.display()))?;
        if root == &drive {
            check_console_output(root, session.path())?;
        }
        mount.stop()?;
        ensure!(!root.exists(), "{} is still mounted", root.display());
    }
    Ok(())
}

#[test]
#[ignore = "requires a WinFsp installation"]
fn mounted_tool_filter_hides_denied_tool() -> Result<()> {
    shim()?;
    let _guard = VOLUME_TEST
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let fixture = repo.join("tests/mcp_server.py");
    let work = tempfile::tempdir()?;
    let root = work.path().join("filtered mount");
    let mut mount = RunningMount::start_with_options(
        &root,
        work.path(),
        None,
        &fixture,
        &["--deny-tool", "do_stuff"],
    )?;
    let denied = fs::symlink_metadata(root.join("tools/do_stuff.exe"));
    assert_eq!(denied.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert!(root.join("tools/lookup.exe").is_file());
    let output = command(root.join("search.exe"))
        .args(["--tools", "do_stuff"])
        .output()?;
    assert_eq!(stdout(&output)?, "");
    mount.stop()
}
