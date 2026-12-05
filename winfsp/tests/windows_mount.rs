#![cfg(windows)]

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, GetLogicalDrives};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const ADAPTER: &str = env!("CARGO_BIN_EXE_mcpfs-winfsp");
const BASH: &str = r"C:\Program Files\Git\bin\bash.exe";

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
        let log = work.join("mount.log");
        let mut launch = command(ADAPTER);
        launch.arg("mount");
        if let Some(timeout) = timeout {
            launch.args(["--request-timeout", timeout]);
        }
        let child = launch
            .arg("stdio://")
            .arg(root)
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
        let search = root.join("search.exe");
        eventually(Duration::from_secs(30), || {
            if let Some(status) = mount.child.try_wait()? {
                bail!("mount exited with {status}: {}", mount.diagnostic());
            }
            Ok(search.is_file())
        })
        .with_context(|| mount.diagnostic())?;
        Ok(mount)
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
        let error: Value = serde_json::from_slice(&output.stdout)?;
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
        let error: Value = serde_json::from_slice(&output.stdout)?;
        assert!(
            error.to_string().to_ascii_lowercase().contains("timeout"),
            "{error}"
        );
        File::create(work.join("release"))?;
    }
    Ok(())
}

#[test]
#[ignore = "requires a WinFsp installation and a free drive letter"]
fn mounted_filesystem() -> Result<()> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let adapter = Path::new(ADAPTER);
    let shim = adapter.with_file_name("mcpfs.exe");
    if !shim.is_file() {
        let mut cargo = command(env!("CARGO"));
        cargo
            .current_dir(repo)
            .args(["build", "--locked", "-p", "mcpfs"]);
        if adapter
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "release")
        {
            cargo.arg("--release");
        }
        stdout(&cargo.output()?)?;
        ensure!(shim.is_file(), "mcpfs.exe is missing next to {ADAPTER}");
    }
    let fixture = repo.join("tests/mcp_server.py");
    let work = tempfile::tempdir()?;
    let directory = work.path().join("directory mount");
    // The returned mask has one bit per drive letter (bit 0 = A).
    let drives = unsafe { GetLogicalDrives() };
    ensure!(drives != 0, "could not query the drive letters");
    let letter = ('M'..='Z')
        .find(|letter| drives & (1 << (*letter as u8 - b'A')) == 0)
        .context("no free drive letter M: through Z:")?;
    let drive = PathBuf::from(format!("{letter}:\\"));
    for (root, timeout) in [(&drive, None), (&directory, Some("30"))] {
        let session = tempfile::tempdir_in(work.path())?;
        let mut mount = RunningMount::start(root, session.path(), timeout, &fixture)?;
        check_files(root, session.path())
            .with_context(|| format!("checking files at {}", root.display()))?;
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
