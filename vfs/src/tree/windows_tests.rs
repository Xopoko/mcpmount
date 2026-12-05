use serde_json::json;

use super::*;
use crate::{Descriptor, search_index};

fn paths(names: &[&str], form: &ToolForm) -> Vec<Paths> {
    Paths::for_mount_options(
        names.len().max(1),
        names.iter().copied(),
        NamingPolicy::Windows,
        form,
    )
    .unwrap()
}

fn at(tree: &Tree, path: &str) -> u64 {
    path.split('/').fold(ROOT, |ino, name| {
        tree.child(tree.node(ino).unwrap(), name)
            .unwrap_or_else(|| panic!("missing {path} at {name}"))
    })
}

fn executable(tree: &Tree, ino: u64) -> &Executable {
    match &tree.node(ino).unwrap().entry.kind {
        Kind::Tool(tool) => &tool.executable,
        Kind::Search(search) => search,
        _ => panic!("expected executable inode"),
    }
}

fn descriptor(tree: &Tree, path: &str) -> Descriptor {
    serde_json::from_slice(
        executable(tree, at(tree, path))
            .descriptor
            .as_ref()
            .unwrap(),
    )
    .unwrap()
}

#[test]
fn windows_case_escaping_reserved_names_and_full_paths() {
    let image = Arc::from(vec![0; 1024]);
    let form = ToolForm::Executable(image);
    let mut paths = paths(&[], &form).pop().unwrap();
    let schema = json!({"inputSchema": {"type": "object"}});
    for name in [
        "AAA", "AaA", "aaa", "nul.txt", "COM¹", "CONOUT$", "log.. ", "~:%", "Café", "page.exe",
    ] {
        paths.add_tool(name, &schema, &form).unwrap();
    }
    let long = "x".repeat(900);
    paths.add_tool(&long, &schema, &form).unwrap();
    let uri = format!("repo://host/alpha/{}/tail", "deep/".repeat(80));
    add_resource(&mut paths, &uri, Entry::resource(&uri, &Value::Null)).unwrap();
    let mut tree = Tree::build(paths).unwrap();
    tree.finish(&form).unwrap();
    for (name, command) in [
        ("AAA", "AAA.exe"),
        ("AaA", "%41a%41.exe"),
        ("aaa", "%61aa.exe"),
        ("nul.txt", "%6Eul.txt.exe"),
        ("COM¹", "%43OM%C2%B9.exe"),
        ("CONOUT$", "%43ONOUT%24.exe"),
        ("log.. ", "log%2E%2E%20.exe"),
        ("~:%", "%7E%3A%25%01.exe"),
        ("Café", "Caf%C3%A9.exe"),
        ("page.exe", "page.exe.exe"),
    ] {
        let path = format!("tools/{command}");
        let Descriptor::Tool {
            name: mcp,
            command: published,
            ..
        } = descriptor(&tree, &path)
        else {
            panic!("expected tool")
        };
        assert_eq!((mcp.as_str(), published.as_str()), (name, command));
        assert_eq!(at(&tree, &path), at(&tree, &path.to_ascii_lowercase()));
    }
    let Descriptor::Search { index, .. } = descriptor(&tree, "SEARCH.EXE") else {
        panic!("expected search index")
    };
    assert!(
        index
            .iter()
            .any(|row| row.path.starts_with("tools/~sha256-") && row.path.ends_with(".exe"))
    );
    assert!(
        index
            .iter()
            .any(|row| row.path.starts_with("resources/repo/~uri-"))
    );
    assert!(
        index
            .iter()
            .all(|row| windows_names::units(&row.path) <= windows_names::MAX_PATH)
    );
}

#[test]
fn named_windows_mount_indexes_merged_aliases_and_scoped_published_paths() {
    let image: Arc<[u8]> = Arc::from(vec![0; 6 * 1024 * 1024]);
    let form = ToolForm::Executable(image.clone());
    let names = ["search.EXE", "Team", "team"];
    let mut paths = paths(&names, &form);
    assert_eq!(
        CatalogBudget::default().remaining() - paths[0].bytes.remaining(),
        image.len()
    );
    let schema = json!({"inputSchema": {"type": "object", "properties": {"flag": {"type":"boolean"}}}, "description":"Find cases"});
    for path in &mut paths {
        path.add_tool("lookup", &schema, &form).unwrap();
    }
    let built: Vec<_> = names
        .into_iter()
        .zip(paths)
        .map(|(name, path)| (name.into(), Tree::build(path).unwrap()))
        .collect();
    let mut tree = Tree::merge(built).unwrap();
    tree.finish(&form).unwrap();

    let Descriptor::Search { index, .. } = descriptor(&tree, "search.exe") else {
        panic!("expected search")
    };
    let merged: BTreeSet<_> = index.iter().map(|row| row.path.as_str()).collect();
    assert_eq!(
        merged,
        BTreeSet::from([
            "tools/Team~lookup.exe",
            "tools/%74eam~lookup.exe",
            "tools/search.EXE~lookup.exe"
        ])
    );
    for path in merged {
        let Descriptor::Tool {
            command,
            options,
            help,
            ..
        } = descriptor(&tree, path)
        else {
            panic!("expected tool")
        };
        assert_eq!(path.rsplit('/').next().unwrap(), command);
        assert!(help.contains(&format!("\nSYNOPSIS\n  {command} --help\n")));
        assert_eq!(options["flag"], "boolean");
        assert!(Arc::ptr_eq(
            &image,
            &executable(&tree, at(&tree, path)).image
        ));
    }

    for directory in ["~server-search.EXE", "Team", "%74eam"] {
        let path = format!("{directory}/search.exe");
        let Descriptor::Search { index, .. } = descriptor(&tree, &path) else {
            panic!("expected scoped search")
        };
        let mut out = Vec::new();
        assert!(search_index(&index, &["--tools".into(), "CASES".into()], &mut out).unwrap());
        assert_eq!(out, format!("{directory}/tools/lookup.exe\n").as_bytes());
        assert!(Arc::ptr_eq(
            &image,
            &executable(&tree, at(&tree, &path)).image
        ));
    }
}

#[test]
fn long_skill_root_is_shortened_once_for_all_members() {
    let form = ToolForm::Executable(Arc::from(&b"MZ"[..]));
    let mut paths = paths(&[], &form).pop().unwrap();
    let root = format!("skill://org/{}/manual", "a".repeat(240));
    for file in ["SKILL.md", "images/figure.png"] {
        let uri = format!("{root}/{file}");
        add_resource(&mut paths, &uri, Entry::resource(&uri, &Value::Null)).unwrap();
        add_skill_file(
            &mut paths,
            &uri,
            Entry::resource(&uri, &Value::Null),
            Some(&root),
        )
        .unwrap();
    }
    let mut tree = Tree::build(paths).unwrap();
    tree.finish(&form).unwrap();
    let Descriptor::Search { index, .. } = descriptor(&tree, "search.exe") else {
        panic!("expected search")
    };
    let skill = &index
        .iter()
        .find(|row| row.namespace == "skills")
        .unwrap()
        .path;
    let (parent, entry) = skill.rsplit_once('/').unwrap();
    assert_eq!(entry, "SKILL.md");
    assert!(parent.starts_with("skills/~uri-"));
    assert_eq!(
        index.iter().filter(|row| row.namespace == "skills").count(),
        1
    );
    let image = at(&tree, &format!("{parent}/images/figure.png"));
    assert!(tree.is_windows_skill_file(image));
}

#[test]
fn canonical_manifest_wins_over_a_case_only_sibling() {
    let form = ToolForm::Executable(Arc::from(&b"MZ"[..]));
    let mut paths = paths(&[], &form).pop().unwrap();
    for uri in ["skill://demo/SKILL.MD", "skill://demo/SKILL.md"] {
        add_resource(&mut paths, uri, Entry::resource(uri, &Value::Null)).unwrap();
    }
    let mut tree = Tree::build(paths).unwrap();
    tree.finish(&form).unwrap();
    let path = "skills/demo/SKILL.md";
    assert_eq!(
        tree.node(at(&tree, path)).unwrap().entry.attrs[URI],
        b"skill://demo/SKILL.md"
    );
    let companion = at(&tree, "skills/demo/%53%4B%49%4C%4C.%4D%44");
    assert_eq!(
        tree.node(companion).unwrap().entry.attrs[URI],
        b"skill://demo/SKILL.MD"
    );
    let Descriptor::Search { index, .. } = descriptor(&tree, "search.exe") else {
        panic!("expected search")
    };
    assert_eq!(
        index
            .iter()
            .find(|row| row.namespace == "skills")
            .unwrap()
            .path,
        path
    );
}

#[test]
fn skill_root_accounts_for_the_longest_member() {
    let form = ToolForm::Executable(Arc::from(&b"MZ"[..]));
    let mut paths = paths(&[], &form).pop().unwrap();
    let root = format!("skill://{}", "r".repeat(145));
    let member = "a".repeat(50);
    for name in [&member, "SKILL.md"] {
        let uri = format!("{root}/{name}");
        add_resource(&mut paths, &uri, Entry::resource(&uri, &Value::Null)).unwrap();
    }
    let mut tree = Tree::build(paths).unwrap();
    tree.finish(&form).unwrap();
    let skills = at(&tree, "skills");
    let [(published, _)] = tree.node(skills).unwrap().children.as_slice() else {
        panic!("expected one skill root")
    };
    assert!(published.starts_with("~uri-"));
    at(&tree, &format!("skills/{published}/SKILL.md"));
    at(&tree, &format!("skills/{published}/{member}"));
}

#[test]
fn a_skill_member_can_use_the_full_path_limit_without_a_prefix_file() {
    let form = ToolForm::Executable(Arc::from(&b"MZ"[..]));
    let mut paths = paths(&[], &form).pop().unwrap();
    let root = "r".repeat(28);
    let member = [
        "a".repeat(40),
        "b".repeat(40),
        "c".repeat(41),
        "d".repeat(40),
    ]
    .join("/");
    let uri = format!("skill://{root}/{member}");
    for uri in [&uri, &format!("skill://{root}/SKILL.md")] {
        add_resource(&mut paths, uri, Entry::resource(uri, &Value::Null)).unwrap();
    }
    let mut tree = Tree::build(paths).unwrap();
    tree.finish(&form).unwrap();
    let path = format!("skills/{root}/{member}");
    assert_eq!(windows_names::units(&path), windows_names::MAX_PATH);
    at(&tree, &path);
}

#[test]
fn unrelated_server_prefix_does_not_limit_a_skill() {
    let form = ToolForm::Executable(Arc::from(&b"MZ"[..]));
    let long_server = "b".repeat(80);
    let [mut a, b] = paths(&["a", &long_server], &form).try_into().ok().unwrap();
    let relative = ["x".repeat(40), "y".repeat(40), "z".repeat(40)].join("/");
    for name in [&relative, "SKILL.md"] {
        let uri = format!("skill://org/{name}");
        add_resource(&mut a, &uri, Entry::resource(&uri, &Value::Null)).unwrap();
    }
    let mut tree = Tree::merge(vec![
        ("a".into(), Tree::build(a).unwrap()),
        (long_server, Tree::build(b).unwrap()),
    ])
    .unwrap();
    tree.finish(&form).unwrap();
    assert_eq!(
        at(&tree, &format!("a/skills/org/{relative}")),
        at(&tree, &format!("skills/org/{relative}"))
    );
}

#[test]
fn parent_shortening_accounts_for_accumulated_case_escapes() {
    let form = ToolForm::Executable(Arc::from(&b"MZ"[..]));
    let mut paths = paths(&[], &form).pop().unwrap();
    let parent = format!("r://h/{}", "x".repeat(169));
    for child in ["a/a/a/a/X", "A/Q", "a/A/Q", "a/a/A/Q", "a/a/a/A/Q"] {
        let uri = format!("{parent}/{child}");
        add_resource(&mut paths, &uri, Entry::resource(&uri, &Value::Null)).unwrap();
    }
    let mut tree = Tree::build(paths).unwrap();
    tree.finish(&form).unwrap();
    let Descriptor::Search { index, .. } = descriptor(&tree, "search.exe") else {
        panic!("expected search")
    };
    let path = &index
        .iter()
        .find(|row| row.path.ends_with("/%61/%61/%61/%61/X"))
        .unwrap()
        .path;
    assert!(path.starts_with("resources/r/h/~sha256-"));
    assert!(
        index
            .iter()
            .all(|row| windows_names::units(&row.path) <= windows_names::MAX_PATH)
    );
    at(&tree, path);
}
