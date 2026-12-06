use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::{MAX_TOOL_INPUT, helper_process};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REASON: usize = 512;

pub(crate) struct CommandPolicy {
    program: PathBuf,
    hidden_env: Arc<[String]>,
    server_names: Vec<Option<String>>,
}

#[derive(Serialize)]
struct ToolCall<'a> {
    version: u8,
    event: &'static str,
    server: Option<&'a str>,
    tool: &'a str,
    arguments: &'a Map<String, Value>,
}

impl CommandPolicy {
    pub(crate) fn new(
        program: PathBuf,
        hidden_env: Arc<[String]>,
        server_names: Vec<Option<String>>,
    ) -> Self {
        Self {
            program,
            hidden_env,
            server_names,
        }
    }

    #[cfg(test)]
    pub(crate) fn hidden_env(&self) -> &[String] {
        &self.hidden_env
    }

    pub(crate) async fn check(
        &self,
        server: usize,
        tool: &str,
        arguments: &Map<String, Value>,
    ) -> Result<(), String> {
        self.check_with_timeout(server, tool, arguments, COMMAND_TIMEOUT)
            .await
    }

    async fn check_with_timeout(
        &self,
        server: usize,
        tool: &str,
        arguments: &Map<String, Value>,
        timeout: Duration,
    ) -> Result<(), String> {
        let call = ToolCall {
            version: 1,
            event: "tools/call",
            server: self.server_names[server].as_deref(),
            tool,
            arguments,
        };
        let mut input = BoundedInput(Vec::new());
        serde_json::to_writer(&mut input, &call)
            .map_err(|error| format!("encoding policy input: {error}"))?;
        input.write_all(b"\n").map_err(|error| error.to_string())?;
        let output = helper_process::run(&self.program, Some(&input.0), &self.hidden_env, timeout)
            .await
            .map_err(|error| {
                if error.kind() == io::ErrorKind::TimedOut {
                    "policy command timed out".into()
                } else {
                    format!("policy command failed: {error}")
                }
            })?;
        if output.status.success() {
            return Ok(());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let reason: String = stdout
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_REASON)
            .collect();
        let reason = reason.trim_end();
        Err(if reason.is_empty() {
            format!("policy command exited with {}", output.status)
        } else {
            reason.to_owned()
        })
    }
}

struct BoundedInput(Vec<u8>);

impl Write for BoundedInput {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_TOOL_INPUT - self.0.len() {
            return Err(io::Error::other(
                "policy input exceeds the tool argument limit",
            ));
        }
        let needed = self.0.len() + data.len();
        if needed > self.0.capacity() {
            let capacity = needed
                .max(self.0.capacity().saturating_mul(2))
                .min(MAX_TOOL_INPUT);
            self.0.reserve_exact(capacity - self.0.len());
        }
        self.0.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper_process::python_helper;

    fn policy(program: PathBuf) -> CommandPolicy {
        CommandPolicy::new(program, Arc::default(), vec![None])
    }

    #[tokio::test]
    async fn policy_fails_closed_on_timeout_bad_program_and_partial_input() {
        let dir = tempfile::tempdir().unwrap();
        let missing = policy(dir.path().join("missing"));
        let error = missing.check(0, "test", &Map::new()).await.unwrap_err();
        assert!(error.contains("policy command failed"), "{error}");

        let slow_dir = tempfile::tempdir().unwrap();
        let slow = policy(python_helper(
            slow_dir.path(),
            "import time\ntime.sleep(30)\n",
        ));
        let error = slow
            .check_with_timeout(0, "test", &Map::new(), Duration::from_millis(150))
            .await
            .unwrap_err();
        assert_eq!(error, "policy command timed out");

        let partial_dir = tempfile::tempdir().unwrap();
        let partial = policy(python_helper(
            partial_dir.path(),
            "import sys\nsys.stdin.buffer.read(1)\n",
        ));
        let mut arguments = Map::new();
        arguments.insert("data".into(), Value::String("x".repeat(1024 * 1024)));
        let error = partial.check(0, "test", &arguments).await.unwrap_err();
        assert!(error.contains("writing stdin"), "{error}");

        arguments.insert("data".into(), Value::String("x".repeat(MAX_TOOL_INPUT)));
        let error = partial.check(0, "test", &arguments).await.unwrap_err();
        assert!(error.contains("exceeds the tool argument limit"), "{error}");
    }
}
