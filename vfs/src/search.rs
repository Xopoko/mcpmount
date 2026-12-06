// Modified in mcpmount, a project based on openai/mcpfs.
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::catalog_budget::CatalogBudget;
use crate::tree::{DESCRIPTION, Entry, FRONTMATTER, NAME, NAMESPACES, ROOT, Tree, URI};

const USAGE: &str = "Usage: search [--tools] [--resources] [--skills] [--] QUERY\n\
Search names and descriptions for a case-insensitive literal substring.\n\
Print matching paths relative to the mount root.";

const ROW: &str = "#[";

fn attr<'a>(entry: &'a Entry, name: &str) -> Option<&'a str> {
    std::str::from_utf8(entry.attrs.get(name)?).ok()
}

fn searchable(
    path: &str,
    namespace: &str,
    entry: &Entry,
    budget: &CatalogBudget,
) -> Result<Option<String>> {
    let uri = attr(entry, URI);
    let mut name = attr(entry, NAME);
    let mut description = attr(entry, DESCRIPTION);
    let mut displayed = path.rsplit('/').next().unwrap_or(path);
    let frontmatter;
    let mut resource_uri = None;
    match namespace {
        "tools" if name.is_none() => return Ok(None),
        "resources" => {
            let Some(uri) = uri else {
                return Ok(None);
            };
            if name == Some(uri) {
                name = None;
            }
            resource_uri = Some(uri);
        }
        "skills" => {
            let Some(skill_root) = uri.and_then(|uri| uri.strip_suffix("/SKILL.md")) else {
                return Ok(None);
            };
            frontmatter = entry
                .attrs
                .get(FRONTMATTER)
                .map(|json| serde_json::from_slice::<Value>(json))
                .transpose()?;
            let skill = frontmatter.as_ref().unwrap_or(&Value::Null);
            name = skill["name"]
                .as_str()
                .or_else(|| skill_root.rsplit('/').next());
            description = skill["description"].as_str().or(description);
            if let Some((parent, _)) = path.rsplit_once('/') {
                displayed = parent.rsplit('/').next().unwrap_or(parent);
            }
        }
        _ => {}
    }
    let extra =
        [name, resource_uri, description].map(|text| text.filter(|text| *text != displayed));
    // Bound the temporary lowercase strings as well as the serialized index.
    let source_bytes = displayed.len() + extra.iter().flatten().map(|v| v.len()).sum::<usize>();
    ensure!(
        source_bytes <= budget.remaining(),
        "catalog exceeds mount byte limit"
    );
    let mut searchable = displayed.to_lowercase();
    for value in extra.into_iter().flatten() {
        searchable.push('\0');
        searchable.push_str(&value.to_lowercase());
    }
    Ok(Some(searchable))
}

fn visit(
    tree: &Tree,
    root: u64,
    prefix: &str,
    budget: &CatalogBudget,
    mut row: impl FnMut(&str, &str, &str) -> Result<()>,
) -> Result<()> {
    let root = tree.node(root).context("missing search root")?;
    for namespace in NAMESPACES {
        let Some(dir) = tree.child(root, namespace).and_then(|ino| tree.node(ino)) else {
            continue;
        };
        let mut path = format!("{prefix}{namespace}");
        // Reuse the path buffer, even when the catalog contains deep hierarchies.
        let mut stack = vec![(path.len(), dir.children.iter())];
        while let Some((prefix, children)) = stack.last_mut() {
            let Some((name, ino)) = children.next() else {
                stack.pop();
                continue;
            };
            let node = tree.node(*ino).context("missing catalog node")?;
            path.truncate(*prefix);
            path.push('/');
            path.push_str(name);
            if let Some(searchable) = searchable(&path, namespace, &node.entry, budget)? {
                row(namespace, &path, &searchable)?;
            }
            if !node.children.is_empty() {
                stack.push((path.len(), node.children.iter()));
            }
        }
    }
    Ok(())
}

pub(crate) fn descriptor(
    tree: &Tree,
    root: u64,
    prefix: &str,
    budget: &CatalogBudget,
) -> Result<Vec<u8>> {
    #[derive(serde::Serialize)]
    struct Row<'a> {
        namespace: &'a str,
        path: &'a str,
        searchable: &'a str,
    }
    budget.write_bytes(|out| {
        out.write_all(br#"{"version":1,"kind":"search","command":"search.exe","index":["#)?;
        let mut first = true;
        visit(tree, root, prefix, budget, |namespace, path, searchable| {
            if !first {
                out.write_all(b",")?;
            }
            first = false;
            serde_json::to_writer(
                &mut *out,
                &Row {
                    namespace,
                    path,
                    searchable,
                },
            )?;
            Ok(())
        })?;
        out.write_all(b"]}")?;
        Ok(())
    })
}

/// Generate one executable with a catalog snapshot in shell comments after exec.
pub(crate) fn script(
    executable: &Path,
    interpreter: &Path,
    tree: &Tree,
    budget: &CatalogBudget,
) -> Result<Vec<u8>> {
    let available = budget
        .remaining()
        .saturating_sub(crate::tool::script_shebang_len(interpreter));
    crate::tool::quoted_len(executable.as_os_str().as_encoded_bytes(), available)
        .context("catalog exceeds mount byte limit")?;
    let mut header = crate::tool::script_shebang(interpreter);
    header.extend_from_slice(
        b"# Search mounted MCP names and descriptions. Run with --help for usage.\nexec ",
    );
    crate::tool::shell_word(&mut header, executable.as_os_str().as_encoded_bytes());
    header.extend_from_slice(b" search \"$0\" \"$@\"\n\n# Catalog snapshot\n");
    budget.write_bytes(|out| {
        out.write_all(&header)?;
        visit(tree, ROOT, "", budget, |_, path, searchable| {
            out.write_all(b"#")?;
            serde_json::to_writer(&mut *out, &(path, searchable))?;
            out.write_all(b"\n")?;
            Ok(())
        })
    })
}

// A consumer such as head may stop reading before every match is written.
fn stdout_open(result: io::Result<()>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        // ERROR_PIPE_NOT_CONNECTED: the reader disconnected its end of a named pipe.
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(233) => Ok(false),
        Err(error) => Err(error),
    }
}

fn run_with(
    args: &[OsString],
    mut out: impl Write,
    search: impl FnOnce(&[bool; NAMESPACES.len()], &str, &mut dyn Write) -> Result<bool>,
) -> Result<bool> {
    let mut scopes = [false; NAMESPACES.len()];
    let mut query = None;
    let mut options = true;
    for arg in args {
        let arg = arg.to_str().context("search arguments must be UTF-8")?;
        if options {
            match arg {
                "-h" | "--help" => {
                    writeln!(out, "{USAGE}")?;
                    out.flush()?;
                    return Ok(true);
                }
                "--" => {
                    options = false;
                    continue;
                }
                _ => {}
            }
            if let Some(flag) = arg.strip_prefix("--")
                && let Some(scope) = NAMESPACES.iter().position(|name| *name == flag)
            {
                scopes[scope] = true;
                continue;
            }
            if arg.starts_with('-') {
                bail!("unknown search option {arg}\n{USAGE}");
            }
        }
        ensure!(query.replace(arg).is_none(), "{USAGE}");
    }
    let query = query
        .filter(|query| !query.is_empty())
        .context(USAGE)?
        .to_lowercase();
    if !scopes.contains(&true) {
        scopes.fill(true);
    }
    if search(&scopes, &query, &mut out)? {
        stdout_open(out.flush())?;
    }
    Ok(true)
}

fn matches(
    namespace: &str,
    searchable: &str,
    scopes: &[bool; NAMESPACES.len()],
    query: &str,
) -> bool {
    NAMESPACES
        .iter()
        .zip(scopes)
        .any(|(name, enabled)| *name == namespace && *enabled)
        && searchable.contains(query)
}

pub fn run(script: &Path, args: &[OsString]) -> Result<bool> {
    run_with(
        args,
        BufWriter::new(io::stdout().lock()),
        |scopes, query, out| {
            let mut catalog =
                BufReader::new(File::open(script).context("opening mounted search script")?);
            let mut line = String::new();
            while catalog.read_line(&mut line)? != 0 {
                if line.starts_with(ROW) {
                    let (path, searchable): (String, String) = serde_json::from_str(&line[1..])
                        .context("invalid mounted search catalog")?;
                    let namespace = path.split('/').next().unwrap_or_default();
                    if matches(namespace, &searchable, scopes, query)
                        && !stdout_open(writeln!(out, "{path}"))?
                    {
                        return Ok(false);
                    }
                }
                line.clear();
            }
            Ok(true)
        },
    )
}

/// Run the search CLI over a mounted executable's descriptor index.
pub fn run_index(index: &[crate::SearchRow], args: &[OsString], out: impl Write) -> Result<bool> {
    run_with(args, out, |scopes, query, out| {
        for row in index {
            if matches(&row.namespace, &row.searchable, scopes, query)
                && !stdout_open(writeln!(out, "{}", row.path))?
            {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Paths, add_resource};
    use serde_json::json;

    struct FailingOutput {
        on_write: bool,
        kind: io::ErrorKind,
    }

    impl Write for FailingOutput {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.on_write {
                return Err(self.kind.into());
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            assert!(!self.on_write, "search flushed after a failed write");
            Err(self.kind.into())
        }
    }

    #[test]
    fn search_accepts_broken_pipe_only_when_printing_results() {
        let index = [crate::SearchRow {
            namespace: "tools".into(),
            path: "tools/example".into(),
            searchable: "example".into(),
        }];
        for on_write in [true, false] {
            let broken_pipe = io::ErrorKind::BrokenPipe;
            let output = |kind| FailingOutput { on_write, kind };
            let query = ["example".into()];
            assert!(run_index(&index, &query, output(broken_pipe)).unwrap());
            assert!(run_index(&index, &query, output(io::ErrorKind::PermissionDenied)).is_err());
            assert!(run_index(&index, &["--help".into()], output(broken_pipe)).is_err());
        }
    }

    #[test]
    fn indexes_the_name_and_uri_of_a_relocated_resource_within_budget() {
        let uri = "notes://team/weekly-plan";
        let child = "notes://team/weekly-plan/draft";
        let mut paths = Paths::for_mount(1, false).unwrap().pop().unwrap();
        add_resource(
            &mut paths,
            uri,
            Entry::resource(uri, &json!({"name": "Meeting Agenda"})),
        )
        .unwrap();
        add_resource(&mut paths, child, Entry::resource(child, &Value::Null)).unwrap();
        let tree = Tree::build(paths).unwrap();
        let build_indexes = |budget: &CatalogBudget| -> Result<_> {
            Ok((
                script(
                    Path::new("mcpfs"),
                    Path::new(crate::DEFAULT_BASH),
                    &tree,
                    budget,
                )?,
                descriptor(&tree, ROOT, "", budget)?,
            ))
        };
        let (script, descriptor) = build_indexes(&CatalogBudget::default()).unwrap();

        let relocated = "resources/notes/team/weekly-plan/~value";
        let (_, script_searchable) = std::str::from_utf8(&script)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with(ROW))
            .map(|line| serde_json::from_str::<(String, String)>(&line[1..]).unwrap())
            .find(|(path, _)| path == relocated)
            .expect("relocated resource in script");
        let crate::Descriptor::Search { index, .. } = serde_json::from_slice(&descriptor).unwrap()
        else {
            panic!("expected search descriptor");
        };
        let row = index
            .iter()
            .find(|row| row.path == relocated)
            .expect("relocated resource in descriptor");
        for searchable in [&script_searchable, &row.searchable] {
            assert!(searchable.split('\0').any(|term| term == "meeting agenda"));
            assert!(searchable.split('\0').any(|term| term == uri));
        }

        let size = script.len() + descriptor.len();
        let exact = CatalogBudget::with_limit(size);
        assert_eq!(build_indexes(&exact).unwrap(), (script, descriptor));
        assert_eq!(exact.remaining(), 0);
        assert!(build_indexes(&CatalogBudget::with_limit(size - 1)).is_err());
    }
}
