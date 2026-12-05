use std::collections::BTreeSet;
use std::fmt::Write as _;

use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

use super::NAMESPACES;

pub(super) const MAX_PATH: usize = 200;
pub(super) const MAX_COMPONENT: usize = 255;
const MAX_SERVER: usize = 80;
const HASH_LEN: usize = "~sha256-".len() + 64;

pub(super) fn units(name: &str) -> usize {
    name.encode_utf16().count()
}

fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap();
    if stem.len() > "CONOUT$".len() {
        return false;
    }
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|digit| {
            matches!(
                digit,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn digest(marker: &str, data: &str) -> String {
    format!("{marker}{:x}", Sha256::digest(data.as_bytes()))
}

/// Apply the additional Windows rules before hashing the encoded component.
fn component(raw: &str, limit: usize) -> String {
    if raw.is_empty() {
        return "~empty".into();
    }
    let limit = limit.min(MAX_COMPONENT);
    let dot_end = raw.trim_end_matches(['.', ' ']).len();
    let reserved = reserved(raw);
    let mut out = String::new();
    let mut hash = None;
    for (i, &byte) in raw.as_bytes().iter().enumerate() {
        if (byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'-')
            || (byte == b'.' && i < dot_end))
            && !(i == 0 && reserved)
        {
            out.push(byte as char);
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
        if out.len() > limit {
            hash.get_or_insert_with(Sha256::new).update(out.as_bytes());
            out.clear();
        }
    }
    if let Some(mut hash) = hash {
        hash.update(out.as_bytes());
        format!("~sha256-{:x}", hash.finalize())
    } else {
        out
    }
}

pub(super) fn tool(raw: &str, limit: usize) -> String {
    format!("{}.exe", component(raw, limit.saturating_sub(4)))
}

pub(super) fn shorten(name: &str, limit: usize, tool: bool) -> String {
    if units(name) <= limit.min(MAX_COMPONENT) {
        return name.into();
    }
    if tool && let Some(base) = name.strip_suffix(".exe") {
        format!("{}.exe", digest("~sha256-", base))
    } else {
        digest("~sha256-", name)
    }
}

pub(super) fn min_units(name: &str, tool: bool) -> usize {
    units(name).min(HASH_LEN + if tool { 4 } else { 0 })
}

pub(super) fn cmp(left: &str, right: &str) -> std::cmp::Ordering {
    left.bytes()
        .map(|b| b.to_ascii_lowercase())
        .cmp(right.bytes().map(|b| b.to_ascii_lowercase()))
}

fn escape_case(name: &str, uppercase_only: bool) -> String {
    let mut escaped = String::new();
    let mut bytes = name.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            escaped.push('%');
            escaped.extend(bytes.by_ref().take(2).map(char::from));
        } else if (uppercase_only && b.is_ascii_uppercase())
            || (!uppercase_only && b.is_ascii_alphabetic())
        {
            write!(escaped, "%{b:02X}").unwrap();
            if !uppercase_only {
                escaped.extend(bytes.map(char::from));
                break;
            }
        } else {
            escaped.push(b as char);
        }
    }
    escaped
}

/// Preserve sorted winners, including names a loser's escaped spelling could otherwise occupy.
pub(super) fn unique(
    original: &str,
    name: String,
    limit: usize,
    tool: bool,
    occupied: &mut BTreeSet<String>,
    originals: &BTreeSet<String>,
) -> Result<String> {
    let first = name.to_ascii_lowercase();
    if units(&name) <= limit
        && (name == original || !originals.contains(&first))
        && occupied.insert(first)
    {
        return Ok(name);
    }
    let base = if tool {
        original.strip_suffix(".exe").unwrap_or(original)
    } else {
        original
    };
    let suffix = if tool { ".exe" } else { "" };
    for fresh in [
        escape_case(base, true),
        escape_case(base, false),
        digest("~sha256-", base),
    ] {
        let candidate = shorten(&format!("{fresh}{suffix}"), limit, tool);
        let key = candidate.to_ascii_lowercase();
        if units(&candidate) <= limit && !originals.contains(&key) && occupied.insert(key) {
            return Ok(candidate);
        }
    }
    anyhow::bail!("cannot publish Windows name {original:?} within {limit} UTF-16 units");
}

pub(super) fn servers<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<(String, String)>> {
    let mut entries: Vec<_> = names
        .into_iter()
        .map(|name| {
            let label = component(name, MAX_SERVER);
            let directory = if NAMESPACES
                .iter()
                .chain(&["search.exe"])
                .any(|fixed| fixed.eq_ignore_ascii_case(&label))
            {
                format!("~server-{label}")
            } else {
                label.clone()
            };
            (label, directory)
        })
        .collect();
    let originals = entries
        .iter()
        .map(|(_, directory)| directory.to_ascii_lowercase())
        .collect();
    let mut order: Vec<_> = (0..entries.len()).collect();
    order.sort_unstable_by(|&a, &b| entries[a].1.cmp(&entries[b].1).then(a.cmp(&b)));
    let mut occupied = BTreeSet::new();
    for index in order {
        let (_, directory) = &mut entries[index];
        *directory = unique(
            directory,
            directory.clone(),
            MAX_SERVER,
            false,
            &mut occupied,
            &originals,
        )?;
    }
    Ok(entries)
}

fn path_units(parts: &[String]) -> usize {
    parts
        .iter()
        .map(|part| units(part) + 1)
        .sum::<usize>()
        .saturating_sub(1)
}

fn uri_parts(uri: &str, limit: usize) -> Option<Vec<String>> {
    let Some((scheme, rest)) = uri.split_once(':') else {
        let path = vec!["~raw".into(), component(uri, MAX_COMPONENT)];
        return (path_units(&path) <= limit).then_some(path);
    };
    let mut path = vec![component(scheme, MAX_COMPONENT)];
    let rest = rest.strip_prefix("//").unwrap_or_else(|| {
        path.push("~opaque".into());
        rest
    });
    let (base, suffix) = rest.split_at(rest.find(['?', '#']).unwrap_or(rest.len()));
    let mut length = path_units(&path);
    let mut segments = base.split('/').peekable();
    while let Some(segment) = segments.next() {
        let mut part = component(segment, MAX_COMPONENT);
        if segments.peek().is_none() && !suffix.is_empty() {
            part = shorten(
                &format!("{part}~suffix{}", component(suffix, MAX_COMPONENT)),
                MAX_COMPONENT,
                false,
            );
        }
        length += 1 + units(&part);
        if length > limit {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

pub(super) fn resource_path(uri: &str, limit: usize) -> Vec<String> {
    let limit = limit - "resources/".len();
    let parts = uri_parts(uri, limit).unwrap_or_else(|| {
        let short = digest("~uri-", uri);
        let scheme = uri.split_once(':').map_or("~raw".into(), |(scheme, _)| {
            component(scheme, MAX_COMPONENT)
        });
        if units(&scheme) + 1 + units(&short) <= limit {
            vec![scheme, short]
        } else {
            vec![short]
        }
    });
    let mut path = vec!["resources".into()];
    path.extend(parts);
    path
}

pub(super) fn legacy_skill_root(uri: &str) -> Option<&str> {
    let legacy = uri.strip_prefix("skill://")?;
    let len = legacy.find('/').unwrap_or(legacy.len());
    Some(&uri[.."skill://".len() + len])
}

pub(super) fn skill_root(root: &str, limit: usize) -> Vec<String> {
    let legacy = root.starts_with("skill://");
    let mut path = vec!["skills".into()];
    if !legacy {
        path.push("~scheme".into());
    }
    let remaining = limit.saturating_sub(path_units(&path) + 1);
    let scheme = if legacy { "skill/".len() } else { 0 };
    if let Some(mut parts) = uri_parts(root, MAX_PATH + scheme) {
        if legacy {
            parts.remove(0);
        }
        if path_units(&parts) <= remaining.max("~uri-".len() + 64) {
            path.extend(parts);
            return path;
        }
    }
    path.push(digest("~uri-", root));
    path
}

pub(super) fn skill_relative(uri: &str, root: &str, limit: usize) -> Result<Vec<String>> {
    let mut path = Vec::new();
    let mut length = 0;
    let relative = uri.strip_prefix(root).unwrap_or("").strip_prefix('/');
    if let Some(relative) = relative {
        let (base, suffix) = relative.split_at(relative.find(['?', '#']).unwrap_or(relative.len()));
        let mut segments = base.split('/').peekable();
        while let Some(segment) = segments.next() {
            let mut part = component(segment, MAX_COMPONENT);
            if segments.peek().is_none() && !suffix.is_empty() {
                part = shorten(
                    &format!("{part}~suffix{}", component(suffix, MAX_COMPONENT)),
                    MAX_COMPONENT,
                    false,
                );
            }
            length += 1 + min_units(&part, false);
            ensure!(
                length <= limit,
                "skill path exceeds Windows path limit: {uri}"
            );
            path.push(part);
        }
    }
    Ok(path)
}

pub(super) fn manifest_priority(name: &str, in_skills: bool) -> bool {
    in_skills && name == "SKILL.md"
}

/// Count the shortest valid relative paths after resolving sibling case collisions.
pub(super) fn skill_tail(
    members: &[(Vec<String>, usize)],
    depth: usize,
    is_file: &impl Fn(usize) -> bool,
) -> Result<usize> {
    let (here, members) =
        members.split_at(members.partition_point(|(parts, _)| parts.len() == depth));
    let mut groups: Vec<_> = members.chunk_by(|a, b| a.0[depth] == b.0[depth]).collect();
    groups.sort_by_key(|group| !manifest_priority(&group[0].0[depth], true));
    let originals = groups
        .iter()
        .map(|group| group[0].0[depth].to_ascii_lowercase())
        .collect();
    let mut occupied = BTreeSet::new();
    let mut longest = if !members.is_empty() && here.iter().any(|(_, id)| is_file(*id)) {
        "/~value".len()
    } else {
        0
    };
    for group in groups {
        let original = &group[0].0[depth];
        let name = unique(
            original,
            original.clone(),
            MAX_COMPONENT,
            false,
            &mut occupied,
            &originals,
        )?;
        longest = longest.max(1 + min_units(&name, false) + skill_tail(group, depth + 1, is_file)?);
    }
    Ok(longest)
}
