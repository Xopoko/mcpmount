#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn mount_help_exits_successfully() {
    for flag in ["--help", "-h"] {
        let output = Command::new(env!("CARGO_BIN_EXE_mcpfs-fusefs"))
            .args(["mount", flag])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert!(
            String::from_utf8(output.stdout).unwrap().starts_with(
                "mcpfs-fusefs mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] SERVER_URI MOUNTPOINT"
            )
        );
    }
}
