#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{self, Command, Stdio};

#[test]
fn search_exits_cleanly_after_stdout_closes() {
    // One match fails at the final flush; thousands fail while matches are printed.
    for rows in [1, 4096] {
        let path = std::env::temp_dir().join(format!("mcpfs-search-{}-{rows}.sh", process::id()));
        let mut script = BufWriter::new(File::create_new(&path).unwrap());
        for row in 0..rows {
            writeln!(script, "#[\"tools/example-{row}\",\"example\"]").unwrap();
        }
        script.into_inner().unwrap();

        let (reader, writer) = UnixStream::pair().unwrap();
        drop(reader);
        let output = Command::new(env!("CARGO_BIN_EXE_mcpfs"))
            .arg("search")
            .arg(&path)
            .arg("example")
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .output();
        fs::remove_file(path).unwrap();

        let output = output.unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{rows} rows: {output:?}"
        );
    }
}
