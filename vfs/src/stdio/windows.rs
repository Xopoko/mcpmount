use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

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

#[cfg(test)]
mod tests {
    use super::*;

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
        let directory = tempfile::tempdir().unwrap();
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
            directory.path().join("launcher").as_os_str(),
            &["PATHEXT".into()],
        )
        .unwrap();
        assert_eq!(qualified, executable);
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
}
