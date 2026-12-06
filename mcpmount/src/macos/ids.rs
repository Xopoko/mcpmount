use std::ops::Range;

use mcpfs_vfs::FileKind;
use nfs3_server::nfs3_types::nfs3::{fileid3, nfsstat3};

pub const ROOT: fileid3 = 1;
const DOT: u64 = 1;
const DOTDOT: u64 = DOT + 1;

pub struct Entry {
    pub ino: u64,
    pub parent: fileid3,
    pub name: Vec<u8>,
    pub kind: FileKind,
    children: Range<fileid3>,
}

pub struct Ids(Vec<Entry>);

impl Ids {
    pub fn build<E, I: IntoIterator<Item = (u64, Vec<u8>, FileKind)>>(
        mut children: impl FnMut(u64) -> Result<I, E>,
    ) -> Result<Self, E> {
        let mut entries = vec![Entry {
            ino: ROOT,
            parent: ROOT,
            name: Vec::new(),
            kind: FileKind::Directory,
            children: 0..0,
        }];
        let mut index = 0;
        // Append all siblings together so a directory's cookies are contiguous.
        while index < entries.len() {
            if entries[index].kind == FileKind::Directory {
                let first = entries.len() as u64 + ROOT;
                let parent = index as u64 + ROOT;
                entries.extend(children(entries[index].ino)?.into_iter().map(
                    |(ino, name, kind)| Entry {
                        ino,
                        parent,
                        name,
                        kind,
                        children: 0..0,
                    },
                ));
                entries[index].children = first..entries.len() as u64 + ROOT;
            }
            index += 1;
        }
        Ok(Self(entries))
    }

    pub fn entry(&self, id: fileid3) -> Result<&Entry, nfsstat3> {
        id.checked_sub(ROOT)
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| self.0.get(index))
            .ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn dir(&self, id: fileid3) -> Result<&Entry, nfsstat3> {
        let entry = self.entry(id)?;
        if entry.kind != FileKind::Directory {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        Ok(entry)
    }

    pub fn lookup(&self, dir: fileid3, name: &[u8]) -> Result<fileid3, nfsstat3> {
        let entry = self.dir(dir)?;
        match name {
            b"." => Ok(dir),
            b".." => Ok(entry.parent),
            _ => {
                let start = (entry.children.start - ROOT) as usize;
                let end = (entry.children.end - ROOT) as usize;
                self.0[start..end]
                    .binary_search_by(|child| child.name.as_slice().cmp(name))
                    .map(|index| entry.children.start + index as u64)
                    .map_err(|_| nfsstat3::NFS3ERR_NOENT)
            }
        }
    }

    pub fn page(&self, dir: fileid3, cookie: u64) -> Result<Listing, nfsstat3> {
        let entry = self.dir(dir)?;
        Listing::new(dir, entry.parent, cookie, entry.children.clone())
    }
}

pub struct ListedEntry {
    pub id: fileid3,
    pub cookie: u64,
    pub dot: Option<&'static [u8]>,
}

pub struct Listing {
    dir: fileid3,
    parent: fileid3,
    dots: Range<u64>,
    children: Range<fileid3>,
}

impl Listing {
    pub fn new(
        dir: fileid3,
        parent: fileid3,
        cookie: u64,
        mut children: Range<fileid3>,
    ) -> Result<Self, nfsstat3> {
        let after_dots = DOTDOT + 1;
        let start = match cookie {
            0 => DOT,
            DOT => DOTDOT,
            DOTDOT => after_dots,
            cookie if children.contains(&(cookie - 1)) => {
                children.start = cookie;
                after_dots
            }
            _ => return Err(nfsstat3::NFS3ERR_BAD_COOKIE),
        };
        Ok(Self {
            dir,
            parent,
            dots: start..after_dots,
            children,
        })
    }
}

impl Iterator for Listing {
    type Item = ListedEntry;

    fn next(&mut self) -> Option<ListedEntry> {
        if let Some(cookie) = self.dots.next() {
            let (id, name): (_, &[u8]) = if cookie == DOT {
                (self.dir, b".")
            } else {
                (self.parent, b"..")
            };
            return Some(ListedEntry {
                id,
                cookie,
                dot: Some(name),
            });
        }
        self.children.next().map(|id| ListedEntry {
            id,
            cookie: id + 1,
            dot: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_have_distinct_ids_and_paging_cookies() {
        use FileKind::{Directory, File};
        let ids = Ids::build(|ino| {
            let children: &[(u64, &[u8], FileKind)] = match ino {
                ROOT => &[(2, b"dir", Directory), (3, b"file", File)],
                2 => &[(3, b"a", File), (3, b"b", File)],
                _ => panic!("read children of a file"),
            };
            Ok::<_, ()>(
                children
                    .iter()
                    .map(|&(ino, name, kind)| (ino, name.to_vec(), kind))
                    .collect::<Vec<_>>(),
            )
        })
        .unwrap();
        let dir = ids.lookup(ROOT, b"dir").unwrap();
        let root_file = ids.lookup(ROOT, b"file").unwrap();
        let a = ids.lookup(dir, b"a").unwrap();
        let b = ids.lookup(dir, b"b").unwrap();
        assert_ne!(root_file, a);
        assert_ne!(a, b);
        assert_eq!(ids.entry(root_file).unwrap().ino, ids.entry(a).unwrap().ino);
        assert_eq!(ids.lookup(dir, b"..").unwrap(), ROOT);
        assert!(ids.lookup(dir, b"A").is_err());
        let first = |dir, cookie| ids.page(dir, cookie).unwrap().next().unwrap();
        let dot = first(dir, 0);
        assert_eq!((dot.id, dot.dot), (dir, Some(b".".as_slice())));
        let dotdot = first(dir, dot.cookie);
        assert_eq!((dotdot.id, dotdot.dot), (ROOT, Some(b"..".as_slice())));
        let a_entry = first(dir, dotdot.cookie);
        assert_eq!(a_entry.id, a);
        let b_entry = first(dir, a_entry.cookie);
        assert_eq!(b_entry.id, b);
        assert!(ids.page(dir, b_entry.cookie).unwrap().next().is_none());
        assert_eq!(first(ROOT, 0).id, ROOT);
        assert_eq!(first(ROOT, first(ROOT, 0).cookie).id, ROOT);
        assert!(matches!(
            ids.page(dir, root_file + 1),
            Err(nfsstat3::NFS3ERR_BAD_COOKIE)
        ));
    }
}
