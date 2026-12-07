// Modified in mcpmount, a project based on openai/mcpfs.
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::tool_filter::ToolFilter;
use crate::{DEFAULT_REQUEST_TIMEOUT, NamingPolicy, ToolForm, credential, mcp, policy, tree};

pub(crate) const LEGACY_TOKEN_ENV: &str = "MCPFS_BEARER_TOKEN";

pub struct Server {
    name: Option<String>,
    uri: String,
    resources: Vec<String>,
    tool_filter: ToolFilter,
    token_env: Option<String>,
    request_timeout: Option<Duration>,
    token_command: Option<PathBuf>,
    command: Vec<OsString>,
    policy_command: Option<(PathBuf, Duration)>,
}

impl Server {
    fn parse(
        name: Option<String>,
        uri: &OsStr,
        mut options: &[OsString],
        mount_timeout: &mut Option<Duration>,
    ) -> Result<Self> {
        let uri = uri.to_str().context("server URI must be UTF-8")?.into();
        let command_flag = if name.is_some() { "--command" } else { "--" };
        let mut server = Self {
            name,
            uri,
            resources: Vec::new(),
            tool_filter: ToolFilter::default(),
            token_env: None,
            request_timeout: None,
            token_command: None,
            command: Vec::new(),
            policy_command: None,
        };
        while !options.is_empty() {
            match options {
                [flag, ..] if flag == "--request-timeout" => {
                    let timeout = if server.name.is_some() {
                        &mut server.request_timeout
                    } else {
                        &mut *mount_timeout
                    };
                    options = take_request_timeout(options, timeout)?;
                }
                [flag, value, tail @ ..] if flag == "--resource" => {
                    let resource = value.to_str().context("resource URI must be UTF-8")?;
                    server.resources.push(resource.into());
                    options = tail;
                }
                [flag, ..] if flag == "--allow-tool" || flag == "--deny-tool" => {
                    let patterns = if flag == "--allow-tool" {
                        &mut server.tool_filter.allow
                    } else {
                        &mut server.tool_filter.deny
                    };
                    let [_, value, tail @ ..] = options else {
                        bail!("{} requires a pattern", flag.to_string_lossy());
                    };
                    let pattern = value
                        .to_str()
                        .filter(|pattern| !pattern.is_empty())
                        .with_context(|| {
                            format!("{} requires a pattern", flag.to_string_lossy())
                        })?;
                    patterns.push(pattern.into());
                    options = tail;
                }
                [flag, tail @ ..] if flag == "--read-only-tools" => {
                    ensure!(!server.tool_filter.read_only, "duplicate --read-only-tools");
                    server.tool_filter.read_only = true;
                    options = tail;
                }
                [flag, value, tail @ ..]
                    if flag == "--bearer-token-env" && server.name.is_some() =>
                {
                    ensure!(
                        server.uri != "stdio://",
                        "--bearer-token-env is only valid for HTTP servers"
                    );
                    ensure!(server.token_env.is_none(), "duplicate --bearer-token-env");
                    let env = value
                        .to_str()
                        .context("environment variable name must be UTF-8")?;
                    ensure!(
                        !env.is_empty() && !env.contains(['=', '\0']),
                        "invalid bearer token environment variable name"
                    );
                    server.token_env = Some(env.into());
                    options = tail;
                }
                [flag, ..] if flag == "--bearer-token-command" => {
                    ensure!(
                        server.uri != "stdio://",
                        "--bearer-token-command is only valid for HTTP servers"
                    );
                    ensure!(
                        server.token_command.is_none(),
                        "duplicate --bearer-token-command"
                    );
                    let [_, program, tail @ ..] = options else {
                        bail!("--bearer-token-command requires a program");
                    };
                    ensure!(
                        !program.is_empty(),
                        "--bearer-token-command requires a program"
                    );
                    server.token_command = Some(program.into());
                    options = tail;
                }
                [flag, command @ ..] if flag == command_flag => {
                    ensure!(
                        !command.is_empty() || server.name.is_none(),
                        "--command requires a program"
                    );
                    server.command = command.to_vec();
                    break;
                }
                _ => bail!("expected MCP server options"),
            }
        }
        ensure!(
            server.token_env.is_none() || server.token_command.is_none(),
            "use either --bearer-token-env or --bearer-token-command, not both"
        );
        if server.uri == "stdio://" {
            ensure!(
                !server.command.is_empty(),
                "stdio:// requires {command_flag} PROGRAM [ARGS...]"
            );
        } else {
            ensure!(
                server.command.is_empty(),
                "{command_flag} is only valid for stdio://"
            );
        }
        Ok(server)
    }

    pub(crate) fn request_timeout(&self, default: Duration) -> Duration {
        self.request_timeout.unwrap_or(default)
    }

    fn bearer_token(&self) -> Result<Option<String>> {
        if self.token_command.is_some() {
            Ok(None)
        } else if let Some(env) = &self.token_env {
            let token =
                std::env::var(env).with_context(|| format!("reading bearer token from {env}"))?;
            ensure!(
                !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
                "invalid bearer token in {env}"
            );
            Ok(Some(token))
        } else if self.name.is_none() && self.uri != "stdio://" {
            Ok(std::env::var(LEGACY_TOKEN_ENV).ok())
        } else {
            Ok(None)
        }
    }

    fn auth<'a>(
        &mut self,
        token: Option<&'a str>,
        token_envs: Arc<[String]>,
    ) -> Option<credential::Auth<'a>> {
        match self.token_command.take() {
            Some(program) => Some(credential::Auth::Command(credential::TokenCommand::new(
                program, token_envs,
            ))),
            None => token.map(credential::Auth::Static),
        }
    }
}

fn token_environment(servers: &[Server]) -> Arc<[String]> {
    std::iter::once(LEGACY_TOKEN_ENV.to_owned())
        .chain(servers.iter().filter_map(|server| server.token_env.clone()))
        .collect()
}

pub(crate) fn command_policy(servers: &[Server]) -> Option<policy::CommandPolicy> {
    // The policy applies to the whole mount. The parser stores it once to
    // preserve parse_mount's existing return type and adapter call sites.
    let (program, timeout) = servers
        .iter()
        .find_map(|server| server.policy_command.as_ref())?;
    let server_names = servers.iter().map(|server| server.name.clone()).collect();
    Some(policy::CommandPolicy::new(
        program.clone(),
        *timeout,
        token_environment(servers),
        server_names,
    ))
}

fn take_request_timeout<'a>(
    args: &'a [OsString],
    timeout: &mut Option<Duration>,
) -> Result<&'a [OsString]> {
    if args.first().is_none_or(|arg| arg != "--request-timeout") {
        return Ok(args);
    }
    ensure!(timeout.is_none(), "duplicate --request-timeout");
    let [_, seconds, rest @ ..] = args else {
        bail!("--request-timeout requires positive seconds");
    };
    *timeout = Some(
        seconds
            .to_str()
            .and_then(|seconds| seconds.parse().ok())
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .filter(|seconds| !seconds.is_zero())
            .context("--request-timeout requires positive seconds")?,
    );
    Ok(rest)
}

fn leading_options<'a>(
    mut args: &'a [OsString],
    timeout: &mut Option<Duration>,
    policy: &mut Option<PathBuf>,
    policy_timeout: &mut Option<Duration>,
) -> Result<&'a [OsString]> {
    // In the legacy named form the first token is a mountpoint, even if it
    // spells an option. In the single-server form the second token is positional.
    while !matches!(args, [_, flag, ..] if flag == "--server")
        && !matches!(args, [_, flag, _, server, ..] if flag == "--request-timeout" && server == "--server")
    {
        match args {
            [flag, ..] if flag == "--request-timeout" => {
                args = take_request_timeout(args, timeout)?;
            }
            [flag, ..] if flag == "--policy-command" => {
                ensure!(policy.is_none(), "duplicate --policy-command");
                let [_, program, tail @ ..] = args else {
                    bail!("--policy-command requires a program");
                };
                ensure!(!program.is_empty(), "--policy-command requires a program");
                *policy = Some(program.into());
                args = tail;
            }
            [flag, ..] if flag == "--policy-timeout" => {
                const INVALID_TIMEOUT: &str =
                    "--policy-timeout requires positive seconds up to 300";
                ensure!(policy_timeout.is_none(), "duplicate --policy-timeout");
                let [_, seconds, tail @ ..] = args else {
                    bail!(INVALID_TIMEOUT);
                };
                *policy_timeout = Some(
                    seconds
                        .to_str()
                        .and_then(|seconds| seconds.parse::<f64>().ok())
                        .filter(|&seconds| seconds <= 300.0)
                        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                        .filter(|seconds| !seconds.is_zero())
                        .context(INVALID_TIMEOUT)?,
                );
                args = tail;
            }
            _ => break,
        }
    }
    Ok(args)
}

/// Parse shared mount arguments, including the mount-wide policy, and return the default
/// deadline for resource and tool requests. A named server can override the deadline in its
/// options before `--command`.
pub fn parse_mount(args: &[OsString]) -> Result<(&Path, Vec<Server>, Duration)> {
    let mut timeout = None;
    let mut policy = None;
    let mut policy_timeout = None;
    let args = leading_options(args, &mut timeout, &mut policy, &mut policy_timeout)?;
    ensure!(
        policy_timeout.is_none() || policy.is_some(),
        "--policy-timeout requires --policy-command"
    );
    let policy = policy.map(|program| {
        (
            program,
            policy_timeout.unwrap_or(policy::DEFAULT_COMMAND_TIMEOUT),
        )
    });
    let [first, options @ ..] = args else {
        bail!("expected MCP server options");
    };
    let named_options = match options {
        [flag, seconds, server, ..]
            if flag == "--request-timeout"
                && seconds != "--"
                && seconds != "--resource"
                && seconds != "--bearer-token-command"
                && server == "--server" =>
        {
            take_request_timeout(options, &mut timeout)?
        }
        _ => options,
    };
    if let [flag, specs @ ..] = named_options
        && flag == "--server"
    {
        let mut names = HashSet::new();
        let mut servers = Vec::new();
        for spec in specs.split(|arg| arg == "--server") {
            let [name, uri, options @ ..] = spec else {
                bail!("--server requires NAME and URI");
            };
            let name = name.to_str().context("server name must be UTF-8")?;
            ensure!(!name.is_empty(), "server name must not be empty");
            ensure!(names.insert(name), "duplicate server name {name}");
            servers.push(Server::parse(
                Some(name.into()),
                uri,
                options,
                &mut timeout,
            )?);
        }
        servers[0].policy_command = policy;
        return Ok((
            Path::new(first),
            servers,
            timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
        ));
    }
    let [mount, options @ ..] = options else {
        bail!("expected MCP server options");
    };
    let mut server = Server::parse(None, first, options, &mut timeout)?;
    server.policy_command = policy;
    Ok((
        Path::new(mount),
        vec![server],
        timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
    ))
}

struct StartupFailure {
    error: anyhow::Error,
    service: Option<Box<mcp::Session>>,
}

async fn start_server(
    mut server: Server,
    token: Option<String>,
    token_envs: Arc<[String]>,
    mut cancelled: watch::Receiver<()>,
    tools: &ToolForm,
    paths: tree::Paths,
) -> Result<(Option<String>, tree::Tree, mcp::Session), StartupFailure> {
    let auth = server.auth(token.as_deref(), token_envs.clone());
    let label = server.name.as_deref().unwrap_or("MCP server");
    let connect = mcp::connect(&server.uri, &server.command, auth, &token_envs);
    let service = tokio::select! {
        biased;
        _ = cancelled.changed() => Err(anyhow!("startup cancelled")),
        result = connect => result.with_context(|| format!("connecting to {label}")),
    }
    .map_err(|error| StartupFailure {
        error,
        service: None,
    })?;
    let discover = async {
        tokio::time::timeout(
            mcp::TIMEOUT,
            mcp::catalog(
                service.peer(),
                &server.resources,
                &server.tool_filter,
                tools,
                paths,
            ),
        )
        .await?
    };
    let tree = tokio::select! {
        biased;
        _ = cancelled.changed() => Err(anyhow!("startup cancelled")),
        result = discover => result.with_context(|| format!("discovering {label}")),
    };
    match tree {
        Ok(tree) => Ok((server.name, tree, service)),
        Err(error) => Err(StartupFailure {
            error,
            service: Some(Box::new(service)),
        }),
    }
}

/// Keeps the MCP clients and their resource watchers alive for a mounted VFS.
pub struct Sessions(pub(crate) Vec<mcp::Session>);

impl Sessions {
    pub async fn shutdown(self) -> Result<()> {
        stop_servers(self.0).await
    }
}

async fn stop_servers(services: Vec<mcp::Session>) -> Result<()> {
    let mut pending = JoinSet::new();
    for service in services {
        pending.spawn(service.cancel());
    }
    let mut stopped = Ok(());
    while let Some(result) = pending.join_next().await {
        stopped = stopped.and(result.and_then(|result| result).map(|_| ()));
    }
    stopped.context("closing MCP sessions")
}

pub(crate) async fn start_servers(
    servers: Vec<Server>,
    naming: NamingPolicy,
    tools: ToolForm,
    stop: impl Future<Output = ()>,
) -> Result<Option<(tree::Tree, Sessions)>> {
    ensure!(!servers.is_empty(), "at least one MCP server is required");
    ensure!(
        servers.len() == 1 || servers.iter().all(|server| server.name.is_some()),
        "multiple MCP servers require names"
    );
    let names = servers.iter().filter_map(|server| server.name.as_deref());
    let paths = tree::Paths::for_mount_options(servers.len(), names, naming, &tools)?;
    let tokens: Vec<_> = servers
        .iter()
        .map(Server::bearer_token)
        .collect::<Result<_>>()?;
    let token_envs = token_environment(&servers);
    let (cancel, cancelled) = watch::channel(());
    let mut pending = JoinSet::new();
    for (index, ((server, token), paths)) in servers.into_iter().zip(tokens).zip(paths).enumerate()
    {
        let token_envs = token_envs.clone();
        let cancelled = cancelled.clone();
        let tools = tools.clone();
        pending.spawn(async move {
            (
                index,
                start_server(server, token, token_envs, cancelled, &tools, paths).await,
            )
        });
    }
    let mut started = Vec::new();
    let mut failure = None;
    let mut incomplete = Vec::new();
    let mut stop_requested = false;
    tokio::pin!(stop);
    loop {
        let result = tokio::select! {
            biased;
            _ = &mut stop, if !stop_requested => {
                stop_requested = true;
                cancel.send_replace(());
                continue;
            }
            result = pending.join_next() => result,
        };
        let Some(result) = result else { break };
        let error = match result {
            Ok((index, Ok(server))) => {
                started.push((index, server));
                continue;
            }
            Ok((_, Err(StartupFailure { error, service }))) => {
                incomplete.extend(service.map(|service| *service));
                error
            }
            Err(error) => error.into(),
        };
        if failure.is_none() {
            failure = Some(error);
            cancel.send_replace(());
        }
    }
    if stop_requested || failure.is_some() {
        incomplete.extend(started.into_iter().map(|(_, (_, _, service))| service));
        let stopped = stop_servers(incomplete).await;
        if stop_requested {
            return stopped.map(|()| None);
        }
        return Err(failure.unwrap());
    }
    // The merged tree records each backend by its position in the services slice.
    started.sort_unstable_by_key(|(index, _)| *index);
    let (mut catalogs, services): (Vec<_>, Vec<_>) = started
        .into_iter()
        .map(|(_, (name, tree, service))| ((name, tree), service))
        .unzip();
    let tree = if catalogs.len() == 1 && catalogs[0].0.is_none() {
        Ok(catalogs.pop().unwrap().1)
    } else {
        tree::Tree::merge(
            catalogs
                .into_iter()
                .map(|(name, tree)| (name.expect("server names in a named mount"), tree))
                .collect(),
        )
    };
    let tree = tree.and_then(|mut tree| {
        tree.finish(&tools)?;
        Ok(tree)
    });
    match tree {
        Ok(tree) => {
            for service in &services {
                mcp::watch_resources(service);
            }
            Ok(Some((tree, Sessions(services))))
        }
        Err(error) => {
            let _ = stop_servers(services).await;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn failed_server_cancels_pending_startup() {
        let args = [
            "/mount",
            "--server",
            "unresponsive",
            "stdio://",
            "--command",
            "/bin/sh",
            "-c",
            "while IFS= read -r line; do :; done",
            "--server",
            "invalid",
            "bad://unsupported",
        ]
        .map(OsString::from);
        let (_, servers, _) = parse_mount(&args).unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            start_servers(
                servers,
                NamingPolicy::Posix,
                ToolForm::bash("mcpfs"),
                std::future::pending(),
            ),
        )
        .await
        .expect("failure should cancel the unresponsive peer")
        .err()
        .expect("invalid endpoint must fail");
        assert_eq!(error.to_string(), "connecting to invalid");
    }

    #[test]
    fn mount_options_are_scoped_to_their_server() {
        let args = [
            "/mount",
            "--server",
            "local",
            "stdio://",
            "--resource",
            "file://a",
            "--command",
            "fixture",
            "--flag",
            "literal",
            "--server",
            "tools",
            "https://example.com/mcp",
            "--bearer-token-env",
            "MCP_REMOTE_TOKEN",
            "--resource",
            "file://b",
        ]
        .map(OsString::from);
        let (mountpoint, servers, _) = parse_mount(&args).unwrap();
        assert_eq!(mountpoint, Path::new("/mount"));
        let [local, remote] = servers.as_slice() else {
            panic!("expected two servers");
        };
        assert_eq!(local.name.as_deref(), Some("local"));
        assert_eq!(local.uri, "stdio://");
        assert_eq!(local.resources, ["file://a"]);
        assert_eq!(local.command, ["fixture", "--flag", "literal"]);
        assert_eq!(remote.name.as_deref(), Some("tools"));
        assert_eq!(remote.uri, "https://example.com/mcp");
        assert_eq!(remote.resources, ["file://b"]);
        assert_eq!(remote.token_env.as_deref(), Some("MCP_REMOTE_TOKEN"));
        assert!(remote.command.is_empty());
    }

    #[test]
    fn single_http_server_accepts_repeated_tool_patterns() {
        let args = [
            "https://example.test/mcp",
            "/mount",
            "--allow-tool",
            "list_*",
            "--deny-tool",
            "*_private",
            "--allow-tool",
            "get_*",
            "--deny-tool",
            "bad/?",
            "--read-only-tools",
        ]
        .map(OsString::from);
        let (_, servers, _) = parse_mount(&args).unwrap();
        let filter = &servers[0].tool_filter;
        assert_eq!(filter.allow, ["list_*", "get_*"]);
        assert_eq!(filter.deny, ["*_private", "bad/?"]);
        assert!(filter.read_only);
    }

    #[test]
    fn single_stdio_server_keeps_filter_flags_after_command_separator() {
        let command = ["fixture", "--allow-tool", "literal", "--read-only-tools"];
        let args = ["stdio://", "/mount", "--deny-tool", "write_*", "--"]
            .into_iter()
            .chain(command)
            .map(OsString::from)
            .collect::<Vec<_>>();
        let (_, servers, _) = parse_mount(&args).unwrap();
        let server = &servers[0];
        assert_eq!(server.tool_filter.deny, ["write_*"]);
        assert!(server.tool_filter.allow.is_empty());
        assert!(!server.tool_filter.read_only);
        assert_eq!(server.command, command);
    }

    #[test]
    fn named_servers_use_their_own_tool_filters() {
        let args = [
            "/mount",
            "--server",
            "local",
            "stdio://",
            "--allow-tool",
            "get_*",
            "--command",
            "fixture",
            "--deny-tool",
            "literal",
            "--read-only-tools",
            "--server",
            "remote",
            "https://example.test/mcp",
            "--read-only-tools",
            "--deny-tool",
            "list_*",
        ]
        .map(OsString::from);
        let (_, servers, _) = parse_mount(&args).unwrap();
        let [local, remote] = servers.as_slice() else {
            panic!("expected two servers");
        };
        assert_eq!(local.tool_filter.allow, ["get_*"]);
        assert!(local.tool_filter.deny.is_empty());
        assert!(!local.tool_filter.read_only);
        assert_eq!(
            local.command,
            ["fixture", "--deny-tool", "literal", "--read-only-tools"]
        );
        assert!(remote.tool_filter.allow.is_empty());
        assert_eq!(remote.tool_filter.deny, ["list_*"]);
        assert!(remote.tool_filter.read_only);
    }

    #[test]
    fn tool_filters_reject_missing_and_empty_patterns_and_duplicate_read_only() {
        let base = ["https://example.test/mcp", "/mount"].map(OsString::from);
        for flag in ["--allow-tool", "--deny-tool"] {
            for value in [None, Some(OsString::new())] {
                let args: Vec<_> = base
                    .clone()
                    .into_iter()
                    .chain([flag.into()])
                    .chain(value)
                    .collect();
                assert_eq!(
                    parse_mount(&args).err().unwrap().to_string(),
                    format!("{flag} requires a pattern")
                );
            }
        }
        let args = base
            .into_iter()
            .chain(["--read-only-tools".into(), "--read-only-tools".into()])
            .collect::<Vec<_>>();
        assert_eq!(
            parse_mount(&args).err().unwrap().to_string(),
            "duplicate --read-only-tools"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn tool_filter_patterns_require_utf8() {
        #[cfg(unix)]
        let invalid = std::os::unix::ffi::OsStringExt::from_vec(vec![0xff]);
        #[cfg(windows)]
        let invalid = std::os::windows::ffi::OsStringExt::from_wide(&[0xd800]);
        let args = [
            "https://example.test/mcp".into(),
            "/mount".into(),
            "--allow-tool".into(),
            invalid,
        ];
        assert_eq!(
            parse_mount(&args).err().unwrap().to_string(),
            "--allow-tool requires a pattern"
        );
    }

    #[test]
    fn credential_command_is_per_http_server_and_excludes_static_tokens() {
        let args = [
            "/mount",
            "--server",
            "a",
            "https://example.test/a",
            "--bearer-token-command",
            "/helper with spaces",
            "--server",
            "b",
            "https://example.test/b",
            "--bearer-token-env",
            "MCP_TEST_TOKEN",
        ]
        .map(OsString::from);
        let (_, servers, _) = parse_mount(&args).unwrap();
        assert_eq!(
            servers[0].token_command.as_deref(),
            Some(Path::new("/helper with spaces"))
        );
        assert!(servers[0].bearer_token().unwrap().is_none());
        assert!(servers[1].token_command.is_none());
        let legacy = [
            "https://example.test",
            "/mount",
            "--bearer-token-command",
            "/helper",
        ]
        .map(OsString::from);
        assert!(parse_mount(&legacy).unwrap().1[0].token_command.is_some());
        for args in [
            &["stdio://", "/mount", "--bearer-token-command", "/helper"][..],
            &["https://example.test", "/mount", "--bearer-token-command"],
            &[
                "/mount",
                "--server",
                "a",
                "https://example.test",
                "--bearer-token-env",
                "MCP_TEST_TOKEN",
                "--bearer-token-command",
                "/helper",
            ],
        ] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            assert!(parse_mount(&args).is_err());
        }
    }

    #[test]
    fn legacy_mount_options_keep_the_single_server_layout() {
        let args = [
            "stdio://",
            "/mount",
            "--resource",
            "file://a",
            "--",
            "fixture",
        ]
        .map(OsString::from);
        let (mountpoint, servers, _) = parse_mount(&args).unwrap();
        assert_eq!(mountpoint, Path::new("/mount"));
        assert_eq!(servers[0].name, None);
        assert_eq!(servers[0].resources, ["file://a"]);
        assert_eq!(servers[0].command, ["fixture"]);
    }

    #[test]
    fn legacy_mount_rejects_missing_stdio_program() {
        for args in [&["stdio://", "/mount"][..], &["stdio://", "/mount", "--"]] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            let error = parse_mount(&args).err().unwrap();
            assert_eq!(error.to_string(), "stdio:// requires -- PROGRAM [ARGS...]");
        }
    }

    #[test]
    fn legacy_mount_rejects_program_for_http() {
        let args = ["https://example.com/mcp", "/mount", "--", "fixture"].map(OsString::from);
        let error = parse_mount(&args).err().unwrap();
        assert_eq!(error.to_string(), "-- is only valid for stdio://");
    }

    #[test]
    fn leading_policy_can_be_combined_with_timeout_in_either_order() {
        let timeout = ["--request-timeout", "0.5"];
        let policy = ["--policy-command", "/path with spaces/check"];
        for leading in [[policy, timeout], [timeout, policy]] {
            let args: Vec<_> = leading
                .into_iter()
                .flatten()
                .chain(["/mnt", "--server", "a", "https://example.test"])
                .map(OsString::from)
                .collect();
            let (mount, servers, timeout) = parse_mount(&args).unwrap();
            assert_eq!(mount, Path::new("/mnt"));
            assert_eq!(timeout, Duration::from_millis(500));
            assert_eq!(
                servers[0]
                    .policy_command
                    .as_ref()
                    .map(|(path, _)| path.as_path()),
                Some(Path::new(policy[1])),
            );
            assert_eq!(
                command_policy(&servers).unwrap().timeout(),
                Duration::from_secs(5)
            );
        }
        for invalid in [
            &["--policy-command"][..],
            &[
                "--policy-command",
                "a",
                "--policy-command",
                "b",
                "https://example.test",
                "/mnt",
            ],
        ] {
            let args: Vec<_> = invalid.iter().map(OsString::from).collect();
            assert!(parse_mount(&args).is_err());
        }
    }

    #[test]
    fn leading_policy_timeout_reaches_the_policy_in_both_mount_forms() {
        let policy = ["--policy-command", "check"];
        let request_timeout = ["--request-timeout", "0.5"];
        for (mount_args, seconds, expected) in [
            (
                &["https://example.test", "/mnt"][..],
                "30.25",
                Duration::from_millis(30_250),
            ),
            (
                &["/mnt", "--server", "a", "https://example.test"][..],
                "300",
                Duration::from_secs(300),
            ),
        ] {
            let policy_timeout = ["--policy-timeout", seconds];
            for leading in [
                [policy_timeout, policy, request_timeout],
                [policy_timeout, request_timeout, policy],
                [policy, policy_timeout, request_timeout],
                [policy, request_timeout, policy_timeout],
                [request_timeout, policy_timeout, policy],
                [request_timeout, policy, policy_timeout],
            ] {
                let args: Vec<_> = leading
                    .into_iter()
                    .flatten()
                    .chain(mount_args.iter().copied())
                    .map(OsString::from)
                    .collect();
                let (mount, servers, timeout) = parse_mount(&args).unwrap();
                assert_eq!(mount, Path::new("/mnt"));
                assert_eq!(timeout, Duration::from_millis(500));
                assert_eq!(command_policy(&servers).unwrap().timeout(), expected);
            }
        }
    }

    #[test]
    fn policy_timeout_rejects_missing_or_invalid_seconds() {
        for value in [
            None,
            Some("bad"),
            Some("0"),
            Some("-1"),
            Some("300.01"),
            Some("NaN"),
            Some("inf"),
        ] {
            let args: Vec<_> = ["--policy-command", "check", "--policy-timeout"]
                .into_iter()
                .chain(value)
                .map(OsString::from)
                .collect();
            assert_eq!(
                parse_mount(&args).err().unwrap().to_string(),
                "--policy-timeout requires positive seconds up to 300",
            );
        }
    }

    #[test]
    fn policy_timeout_requires_a_command_and_can_only_be_set_once() {
        for (leading, expected) in [
            (
                &["--policy-timeout", "10"][..],
                "--policy-timeout requires --policy-command",
            ),
            (
                &[
                    "--policy-timeout",
                    "10",
                    "--policy-command",
                    "check",
                    "--policy-timeout",
                    "20",
                ][..],
                "duplicate --policy-timeout",
            ),
        ] {
            let args: Vec<_> = leading
                .iter()
                .copied()
                .chain(["https://example.test", "/mnt"])
                .map(OsString::from)
                .collect();
            assert_eq!(parse_mount(&args).err().unwrap().to_string(), expected);
        }
    }

    #[test]
    fn legacy_mountpoint_can_spell_request_timeout() {
        for args in [
            &[
                "stdio://",
                "--request-timeout",
                "--",
                "python3",
                "server.py",
            ][..],
            &[
                "--request-timeout",
                "--server",
                "fixture",
                "stdio://",
                "--command",
                "python3",
                "server.py",
            ],
        ] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            let (mount, servers, timeout) = parse_mount(&args).unwrap();
            assert_eq!(mount, Path::new("--request-timeout"));
            assert_eq!(servers[0].command, ["python3", "server.py"]);
            assert_eq!(timeout, DEFAULT_REQUEST_TIMEOUT);
        }
    }

    #[test]
    fn legacy_named_mountpoint_can_spell_a_policy_flag() {
        for mountpoint in ["--policy-command", "--policy-timeout"] {
            for (request_options, expected) in [
                (&[][..], DEFAULT_REQUEST_TIMEOUT),
                (&["--request-timeout", "2"][..], Duration::from_secs(2)),
            ] {
                let args: Vec<_> = [mountpoint]
                    .into_iter()
                    .chain(request_options.iter().copied())
                    .chain(["--server", "a", "https://example.test"])
                    .map(OsString::from)
                    .collect();
                let (mount, servers, timeout) = parse_mount(&args).unwrap();
                assert_eq!(mount, Path::new(mountpoint));
                assert_eq!(timeout, expected);
                assert!(command_policy(&servers).is_none());
            }
        }
    }

    #[test]
    fn legacy_request_timeout_mountpoint_can_precede_a_credential_command() {
        let args = [
            "https://example.test",
            "--request-timeout",
            "--bearer-token-command",
            "--server",
        ]
        .map(OsString::from);
        let (mount, servers, timeout) = parse_mount(&args).unwrap();
        assert_eq!(mount, Path::new("--request-timeout"));
        assert_eq!(timeout, DEFAULT_REQUEST_TIMEOUT);
        assert!(servers[0].name.is_none());
        assert_eq!(
            servers[0].token_command.as_deref(),
            Some(Path::new("--server"))
        );
    }

    #[test]
    fn request_timeout_is_positive_and_does_not_consume_stdio_arguments() {
        let args = [
            "--request-timeout",
            "0.125",
            "stdio://",
            "/mount",
            "--",
            "program",
            "--request-timeout",
            "42",
        ]
        .map(OsString::from);
        let (mount, servers, timeout) = parse_mount(&args).unwrap();
        assert_eq!(mount, Path::new("/mount"));
        assert_eq!(timeout, Duration::from_millis(125));
        assert_eq!(servers[0].command, ["program", "--request-timeout", "42"]);
        let args = [
            "/mount",
            "--request-timeout",
            "2.5",
            "--server",
            "local",
            "https://example.com",
        ]
        .map(OsString::from);
        assert_eq!(parse_mount(&args).unwrap().2, Duration::from_millis(2500));
        let args = [
            "https://example.com",
            "/mount",
            "--resource",
            "repo://item",
            "--request-timeout",
            "0.5",
        ]
        .map(OsString::from);
        assert_eq!(parse_mount(&args).unwrap().2, Duration::from_millis(500));
        let args = ["https://example.com", "/mount"].map(OsString::from);
        assert_eq!(parse_mount(&args).unwrap().2, DEFAULT_REQUEST_TIMEOUT);
    }

    #[test]
    fn named_request_timeout_overrides_the_global_default() {
        let args = [
            "--request-timeout",
            "2.5",
            "/mount",
            "--server",
            "local",
            "stdio://",
            "--request-timeout",
            "0.125",
            "--command",
            "program",
            "--request-timeout",
            "42",
            "--server",
            "remote",
            "https://example.com",
            "--server",
            "slow",
            "https://example.net",
            "--request-timeout",
            "30",
        ]
        .map(OsString::from);
        let (_, servers, default) = parse_mount(&args).unwrap();
        assert_eq!(default, Duration::from_millis(2500));
        assert_eq!(
            servers[0].request_timeout(default),
            Duration::from_millis(125)
        );
        assert_eq!(servers[0].command, ["program", "--request-timeout", "42"]);
        assert_eq!(servers[1].request_timeout(default), default);
        assert_eq!(servers[2].request_timeout(default), Duration::from_secs(30));
    }

    #[test]
    fn request_timeout_rejects_missing_invalid_and_duplicate_values() {
        let flag = "--request-timeout";
        for prefix in [
            &["https://example.com", "/mount"][..],
            &["/mount", "--server", "local", "https://example.com"],
        ] {
            for (options, expected) in [
                (&[flag][..], "requires positive seconds"),
                (&[flag, "0"], "requires positive seconds"),
                (&[flag, "-1"], "requires positive seconds"),
                (&[flag, "NaN"], "requires positive seconds"),
                (&[flag, "inf"], "requires positive seconds"),
                (&[flag, "foo"], "requires positive seconds"),
                (&[flag, "1", flag, "2"], "duplicate --request-timeout"),
            ] {
                let args: Vec<_> = prefix.iter().chain(options).map(OsString::from).collect();
                let error = parse_mount(&args).err().unwrap();
                assert!(error.to_string().contains(expected), "{args:?}: {error}");
            }
        }
        let args = [
            flag,
            "1",
            "/mount",
            flag,
            "2",
            "--server",
            "name",
            "https://example.com",
        ];
        let error = parse_mount(&args.map(OsString::from)).err().unwrap();
        assert_eq!(error.to_string(), "duplicate --request-timeout");
    }

    #[test]
    fn named_mount_rejects_duplicate_names() {
        let args = [
            "/mount",
            "--server",
            "same",
            "https://example.com/mcp",
            "--server",
            "same",
            "https://example.com/mcp",
        ]
        .map(OsString::from);
        assert!(
            parse_mount(&args)
                .err()
                .unwrap()
                .to_string()
                .contains("duplicate server name")
        );
    }

    #[test]
    fn credential_and_policy_hide_all_mount_token_variables() {
        let args = [
            "--policy-command",
            "policy",
            "/mount",
            "--server",
            "helper",
            "https://example.test/helper",
            "--bearer-token-command",
            "credential",
            "--server",
            "a",
            "https://example.test/a",
            "--bearer-token-env",
            "A_TOKEN",
            "--server",
            "b",
            "https://example.test/b",
            "--bearer-token-env",
            "B_TOKEN",
        ]
        .map(OsString::from);
        let (_, mut servers, _) = parse_mount(&args).unwrap();
        let policy = command_policy(&servers).unwrap();
        let token_envs = token_environment(&servers);
        let Some(credential::Auth::Command(helper)) = servers[0].auth(None, token_envs) else {
            panic!("expected a credential helper");
        };
        let expected = ["MCPFS_BEARER_TOKEN", "A_TOKEN", "B_TOKEN"];
        assert_eq!(helper.hidden_env(), expected);
        assert_eq!(policy.hidden_env(), expected);
    }
}
