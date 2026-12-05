use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub(super) mod job;

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

#[cfg(any(windows, test))]
#[derive(Default)]
pub(super) struct WriteOrder(Option<tokio::sync::oneshot::Receiver<()>>);

#[cfg(any(windows, test))]
impl WriteOrder {
    pub(super) fn queue(
        &mut self,
        write: impl Future<Output = io::Result<()>> + Send + 'static,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        // rmcp calls send() in message order but polls its futures in separate tasks.
        let (complete, next) = tokio::sync::oneshot::channel();
        let previous = self.0.replace(next);
        async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let result = write.await;
            drop(complete);
            result
        }
    }
}

fn resolve_in(
    program: &Path,
    paths: impl Iterator<Item = PathBuf>,
    extensions: &OsStr,
) -> io::Result<PathBuf> {
    let extensions = extensions.to_string_lossy();
    let extensions: Vec<_> = extensions
        .split(';')
        .filter(|ext| {
            [".COM", ".EXE", ".BAT", ".CMD"]
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
        .collect();
    for dir in paths {
        let base = dir.join(program);
        if program.extension().is_some() {
            if base.is_file() {
                return std::path::absolute(base);
            }
        } else {
            for ext in &extensions {
                let candidate = base.with_extension(&ext[1..]);
                if candidate.is_file() {
                    return std::path::absolute(candidate);
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("stdio program {} was not found", program.display()),
    ))
}

#[cfg(windows)]
pub(crate) fn resolve(program: &OsStr, removed: &[String]) -> io::Result<PathBuf> {
    let program = Path::new(program);
    let qualified = program.is_absolute()
        || program
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty());
    if qualified && program.extension().is_some() {
        return Ok(program.to_owned());
    }
    let from_env = |name| {
        if removed
            .iter()
            .any(|removed| removed.eq_ignore_ascii_case(name))
        {
            None
        } else {
            std::env::var_os(name)
        }
    };
    let extensions = from_env("PATHEXT").unwrap_or_else(|| DEFAULT_PATHEXT.into());
    if qualified {
        return resolve_in(program, std::iter::once(PathBuf::new()), &extensions);
    }
    let path = from_env("PATH").unwrap_or_default();
    resolve_in(
        program,
        std::env::split_paths(&path).filter(|dir| !dir.as_os_str().is_empty()),
        &extensions,
    )
}

#[cfg(windows)]
pub(crate) fn command(
    program: &OsStr,
    args: &[std::ffi::OsString],
    removed: &[String],
) -> io::Result<tokio::process::Command> {
    let path = resolve(program, removed)?;
    let batch = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    let path = if batch {
        std::path::absolute(path)?
    } else {
        path
    };
    let special = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|b| matches!(b, b'%' | b'^'));
    let mut command = if batch && special {
        literal_batch_command(&path, args, removed)?
    } else {
        let mut command = tokio::process::Command::new(path);
        command.args(args);
        command
    };
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    Ok(command)
}

#[cfg(windows)]
fn literal_batch_command(
    path: &Path,
    args: &[std::ffi::OsString],
    removed: &[String],
) -> io::Result<tokio::process::Command> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let path = path.as_os_str().encode_wide();
    let mut line = vec![u16::from(b'"')];
    for ch in path {
        if matches!(ch, 0 | 10 | 13 | 34) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid batch path",
            ));
        }
        line.push(ch);
    }
    line.push(u16::from(b'"'));
    for arg in args {
        batch_argument(&mut line, arg)?;
    }

    let mut directory = [0; 260];
    // SAFETY: the buffer has room for the declared number of UTF-16 units.
    let len =
        unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    if len == 0 || len >= directory.len() {
        return Err(io::Error::last_os_error());
    }
    let cmd = PathBuf::from(OsString::from_wide(&directory[..len])).join("cmd.exe");
    let mut variable = "MCPFS_STDIO_BATCH_COMMAND".to_owned();
    while removed
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&variable))
    {
        variable.push('_');
    }
    // cmd expands the variable once. Percent signs in its value stay literal.
    let mut command = tokio::process::Command::new(cmd);
    command
        .raw_arg(format!(r#"/d /e:on /v:off /s /c "%{variable}%""#))
        .env(variable, OsString::from_wide(&line));
    Ok(command)
}

#[cfg(windows)]
fn batch_argument(line: &mut Vec<u16>, arg: &OsStr) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let raw = arg.as_encoded_bytes();
    if raw.iter().any(|ch| matches!(ch, b'\0' | b'\r' | b'\n')) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid batch argument",
        ));
    }
    let quoted = raw.is_empty()
        || raw.ends_with(b"\\")
        || raw.iter().any(|ch| {
            ch.is_ascii() && !ch.is_ascii_alphanumeric() && !br"#$*+-./:?@\_".contains(ch)
        });
    line.push(u16::from(b' '));
    if quoted {
        line.push(QUOTE);
    }
    let mut backslashes = 0;
    for ch in arg.encode_wide() {
        if ch == BACKSLASH {
            backslashes += 1;
        } else {
            if ch == QUOTE {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                line.push(QUOTE);
            }
            backslashes = 0;
        }
        line.push(ch);
    }
    if quoted {
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_write_cannot_pass_a_queued_request() {
        let mut order = WriteOrder::default();
        let mut request = Box::pin(order.queue(async { Ok(()) }));
        let mut cancel = Box::pin(order.queue(async { Ok(()) }));
        assert!(futures::poll!(&mut cancel).is_pending());
        request.as_mut().await.unwrap();
        cancel.await.unwrap();
    }

    #[test]
    fn resolves_windows_programs_in_path_and_extension_order() {
        let early = tempfile::tempdir().unwrap();
        let late = tempfile::tempdir().unwrap();
        for (dir, name) in [
            (&early, "tool.EXE"),
            (&early, "tool.CMD"),
            (&early, "tool.PS1"),
            (&late, "tool.COM"),
            (&late, "shim.BAT"),
        ] {
            std::fs::write(dir.path().join(name), []).unwrap();
        }
        let paths = || [early.path().to_owned(), late.path().to_owned()].into_iter();
        for (program, extensions, expected) in [
            ("tool", DEFAULT_PATHEXT, early.path().join("tool.EXE")),
            ("tool", ".PS1;.CMD;.EXE", early.path().join("tool.CMD")),
            ("tool.COM", ".EXE", late.path().join("tool.COM")),
            ("shim", DEFAULT_PATHEXT, late.path().join("shim.BAT")),
        ] {
            assert_eq!(
                resolve_in(Path::new(program), paths(), extensions.as_ref()).unwrap(),
                expected
            );
        }
        assert_eq!(
            resolve_in(Path::new("tool"), paths(), ".PS1".as_ref())
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound,
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn runs_a_resolved_cmd_launcher_with_arguments() {
        let directory = tempfile::tempdir_in(".").unwrap();
        std::fs::write(
            directory.path().join("launcher.CMD"),
            b"@echo off\r\necho(%~1\r\n",
        )
        .unwrap();
        let executable = resolve_in(
            Path::new("launcher"),
            [directory.path().to_owned()].into_iter(),
            DEFAULT_PATHEXT.as_ref(),
        )
        .unwrap();
        let qualified = resolve(
            std::path::absolute(directory.path().join("launcher"))
                .unwrap()
                .as_os_str(),
            &["PATHEXT".into()],
        )
        .unwrap();
        assert_eq!(qualified, executable);
        assert_eq!(
            resolve(
                directory.path().join("launcher").as_os_str(),
                &["PATHEXT".into()]
            )
            .unwrap(),
            executable,
        );
        let output = tokio::process::Command::new(qualified)
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .arg("two words")
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            std::str::from_utf8(&output.stdout).unwrap().trim(),
            "two words"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn launcher_directory_percent_signs_are_literal() {
        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("%MCPFS_REVIEW_LITERAL% & test");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(
            parent.join("launcher.CMD"),
            b"@echo off\r\nsetlocal DisableDelayedExpansion\r\nset \"actual=%~1\"\r\nset actual\r\n",
        )
        .unwrap();
        let mut launcher = command(
            parent.join("launcher").as_os_str(),
            &["two words %MCPFS_REVIEW_LITERAL% !".into()],
            &[],
        )
        .unwrap();
        let output = launcher
            .env("MCPFS_REVIEW_LITERAL", "wrong")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "actual=two words %MCPFS_REVIEW_LITERAL% !"
        );
    }
}
