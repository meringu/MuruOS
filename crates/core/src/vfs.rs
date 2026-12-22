//! A small in-memory filesystem. Nodes live in an arena and are addressed by [`NodeId`].

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub type NodeId = usize;
pub const ROOT: NodeId = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    Invalid,
}

#[derive(Debug, Clone)]
enum Kind {
    File(Vec<u8>),
    Dir(BTreeMap<String, NodeId>),
    Free,
}

#[derive(Debug, Clone)]
struct Node {
    kind: Kind,
    parent: NodeId,
    /// Programs that have it open hold this too.
    open: Rc<()>,
    /// `Vfs::changes` after the last change to it, or to something in it
    changed: u64,
}

#[derive(Debug, Clone)]
pub struct Vfs {
    nodes: Vec<Node>,
    free: Vec<NodeId>,
    /// Removed, but maybe still open somewhere.
    removed: Vec<NodeId>,
    /// How many there have been
    changes: u64,
}

impl Default for Vfs {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeType {
    File,
    Dir,
}

impl Vfs {
    pub fn new() -> Self {
        Vfs {
            nodes: alloc::vec![Node { kind: Kind::Dir(BTreeMap::new()), parent: ROOT, open: Rc::new(()), changed: 0 }],
            free: Vec::new(),
            removed: Vec::new(),
            changes: 0,
        }
    }

    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// What `changes` was after the last change to a file, or to something in a folder
    pub fn changed_at(&self, id: NodeId) -> u64 {
        self.nodes[id].changed
    }

    fn changed(&mut self, mut id: NodeId) {
        self.changes += 1;
        self.nodes[id].changed = self.changes;
        while id != ROOT {
            id = self.nodes[id].parent;
            self.nodes[id].changed = self.changes;
        }
    }

    /// Removes everything in a folder.
    pub fn clear(&mut self, folder: NodeId) -> Result<(), FsError> {
        for (name, id) in self.list(folder)? {
            let is_folder = self.node_type(id) == NodeType::Dir;
            if is_folder {
                self.clear(id)?;
            }
            self.remove(folder, &name, is_folder)?;
        }
        Ok(())
    }

    fn alloc(&mut self, kind: Kind, parent: NodeId) -> NodeId {
        let nodes = &mut self.nodes;
        self.removed.retain(|&id| {
            let open = Rc::strong_count(&nodes[id].open) > 1;
            if !open {
                nodes[id].kind = Kind::Free;
                self.free.push(id);
            }
            open
        });
        let node = Node { kind, parent, open: Rc::new(()), changed: self.changes };
        if let Some(id) = self.free.pop() {
            self.nodes[id] = node;
            id
        } else {
            self.nodes.push(node);
            self.nodes.len() - 1
        }
    }

    /// While this is held, the node stays as it is, even when it is removed from its folder.
    pub fn hold(&self, id: NodeId) -> Rc<()> {
        self.nodes[id].open.clone()
    }

    pub fn node_type(&self, id: NodeId) -> NodeType {
        match self.nodes[id].kind {
            Kind::Dir(_) => NodeType::Dir,
            _ => NodeType::File,
        }
    }

    pub fn size(&self, id: NodeId) -> u64 {
        match &self.nodes[id].kind {
            Kind::File(d) => d.len() as u64,
            _ => 0,
        }
    }

    pub fn parent(&self, id: NodeId) -> NodeId {
        self.nodes[id].parent
    }

    /// Resolve `path` starting at `base` (or the root when the path is absolute).
    /// Understands `.` and `..`; empty components are ignored.
    pub fn resolve(&self, base: NodeId, path: &str) -> Result<NodeId, FsError> {
        let mut cur = if path.starts_with('/') { ROOT } else { base };
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => cur = self.nodes[cur].parent,
                name => match &self.nodes[cur].kind {
                    Kind::Dir(m) => cur = *m.get(name).ok_or(FsError::NotFound)?,
                    _ => return Err(FsError::NotDir),
                },
            }
        }
        Ok(cur)
    }

    /// Split a path into (directory node, final name). The directory must exist.
    pub fn resolve_parent<'a>(&self, base: NodeId, path: &'a str) -> Result<(NodeId, &'a str), FsError> {
        let trimmed = path.trim_end_matches('/');
        let (dir, name) = match trimmed.rfind('/') {
            Some(0) => ("/", &trimmed[1..]),
            Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
            None => (".", trimmed),
        };
        if name.is_empty() || name == "." || name == ".." {
            return Err(FsError::Invalid);
        }
        let d = self.resolve(base, dir)?;
        if self.node_type(d) != NodeType::Dir {
            return Err(FsError::NotDir);
        }
        Ok((d, name))
    }

    fn entries_mut(&mut self, dir: NodeId) -> Result<&mut BTreeMap<String, NodeId>, FsError> {
        match &mut self.nodes[dir].kind {
            Kind::Dir(m) => Ok(m),
            _ => Err(FsError::NotDir),
        }
    }

    pub fn list(&self, dir: NodeId) -> Result<Vec<(String, NodeId)>, FsError> {
        match &self.nodes[dir].kind {
            Kind::Dir(m) => Ok(m.iter().map(|(k, v)| (k.clone(), *v)).collect()),
            _ => Err(FsError::NotDir),
        }
    }

    pub fn create_file(&mut self, dir: NodeId, name: &str) -> Result<NodeId, FsError> {
        if self.entries_mut(dir)?.contains_key(name) {
            return Err(FsError::Exists);
        }
        let id = self.alloc(Kind::File(Vec::new()), dir);
        self.entries_mut(dir)?.insert(name.to_string(), id);
        self.changed(id);
        Ok(id)
    }

    pub fn create_dir(&mut self, dir: NodeId, name: &str) -> Result<NodeId, FsError> {
        if self.entries_mut(dir)?.contains_key(name) {
            return Err(FsError::Exists);
        }
        let id = self.alloc(Kind::Dir(BTreeMap::new()), dir);
        self.entries_mut(dir)?.insert(name.to_string(), id);
        self.changed(id);
        Ok(id)
    }

    /// Create every missing directory along an absolute or relative path.
    pub fn mkdir_p(&mut self, base: NodeId, path: &str) -> Result<NodeId, FsError> {
        let mut cur = if path.starts_with('/') { ROOT } else { base };
        for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if part == ".." {
                cur = self.nodes[cur].parent;
                continue;
            }
            cur = match self.entries_mut(cur)?.get(part).copied() {
                Some(id) if self.node_type(id) == NodeType::Dir => id,
                Some(_) => return Err(FsError::NotDir),
                None => self.create_dir(cur, part)?,
            };
        }
        Ok(cur)
    }

    pub fn remove(&mut self, dir: NodeId, name: &str, want_dir: bool) -> Result<(), FsError> {
        let id = *self.entries_mut(dir)?.get(name).ok_or(FsError::NotFound)?;
        match (&self.nodes[id].kind, want_dir) {
            (Kind::Dir(m), true) if !m.is_empty() => return Err(FsError::NotEmpty),
            (Kind::Dir(_), false) => return Err(FsError::IsDir),
            (Kind::File(_), true) => return Err(FsError::NotDir),
            _ => {}
        }
        self.entries_mut(dir)?.remove(name);
        self.removed.push(id);
        self.changed(dir);
        Ok(())
    }

    /// Move `from_dir/from` to `to_dir/to`, replacing a file at the destination.
    pub fn rename(&mut self, from_dir: NodeId, from: &str, to_dir: NodeId, to: &str) -> Result<(), FsError> {
        let id = *self.entries_mut(from_dir)?.get(from).ok_or(FsError::NotFound)?;
        // Refuse to move a directory into itself.
        let mut p = to_dir;
        loop {
            if p == id {
                return Err(FsError::Invalid);
            }
            if p == ROOT {
                break;
            }
            p = self.nodes[p].parent;
        }
        if let Some(&existing) = self.entries_mut(to_dir)?.get(to) {
            if existing == id {
                return Ok(());
            }
            self.remove(to_dir, to, self.node_type(existing) == NodeType::Dir)?;
        }
        self.entries_mut(from_dir)?.remove(from);
        self.entries_mut(to_dir)?.insert(to.to_string(), id);
        self.nodes[id].parent = to_dir;
        self.changed(from_dir);
        self.changed(to_dir);
        Ok(())
    }

    pub fn read(&self, id: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        match &self.nodes[id].kind {
            Kind::File(d) => {
                let off = (offset as usize).min(d.len());
                let n = buf.len().min(d.len() - off);
                buf[..n].copy_from_slice(&d[off..off + n]);
                Ok(n)
            }
            _ => Err(FsError::IsDir),
        }
    }

    pub fn write(&mut self, id: NodeId, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        self.changed(id);
        match &mut self.nodes[id].kind {
            Kind::File(d) => {
                let off = offset as usize;
                if off > d.len() {
                    d.resize(off, 0);
                }
                let end = off + data.len();
                if end > d.len() {
                    d.resize(end, 0);
                }
                d[off..end].copy_from_slice(data);
                Ok(data.len())
            }
            _ => Err(FsError::IsDir),
        }
    }

    pub fn set_len(&mut self, id: NodeId, len: u64) -> Result<(), FsError> {
        self.changed(id);
        match &mut self.nodes[id].kind {
            Kind::File(d) => {
                d.resize(len as usize, 0);
                Ok(())
            }
            _ => Err(FsError::IsDir),
        }
    }

    /// Whole-file helpers, mostly for the shell and the initramfs loader.
    pub fn read_all(&self, id: NodeId) -> Result<&[u8], FsError> {
        match &self.nodes[id].kind {
            Kind::File(d) => Ok(d),
            _ => Err(FsError::IsDir),
        }
    }

    pub fn write_file(&mut self, base: NodeId, path: &str, data: &[u8]) -> Result<NodeId, FsError> {
        let (dir, name) = self.resolve_parent(base, path)?;
        let id = match self.entries_mut(dir)?.get(name).copied() {
            Some(id) => id,
            None => self.create_file(dir, name)?,
        };
        self.set_len(id, 0)?;
        self.write(id, 0, data)?;
        Ok(id)
    }

    /// Absolute path of a directory, for `pwd` and prompts.
    pub fn path_of(&self, mut id: NodeId) -> String {
        if id == ROOT {
            return "/".to_string();
        }
        let mut parts: Vec<String> = Vec::new();
        while id != ROOT {
            let parent = self.nodes[id].parent;
            if let Kind::Dir(m) = &self.nodes[parent].kind {
                if let Some((name, _)) = m.iter().find(|(_, &v)| v == id) {
                    parts.push(name.clone());
                }
            }
            id = parent;
        }
        parts.reverse();
        let mut s = String::new();
        for p in parts {
            s.push('/');
            s.push_str(&p);
        }
        s
    }

    /// Unpack a ustar archive (an initramfs) into the tree.
    pub fn load_tar(&mut self, tar: &[u8]) -> Result<(), FsError> {
        let mut pos = 0;
        while pos + 512 <= tar.len() {
            let h = &tar[pos..pos + 512];
            if h.iter().all(|&b| b == 0) {
                break;
            }
            let name = cstr(&h[0..100]);
            let prefix = cstr(&h[345..500]);
            let size = parse_octal(&h[124..136]);
            let kind = h[156];
            let full = if prefix.is_empty() { name.to_string() } else { alloc::format!("{prefix}/{name}") };
            let path = full.trim_start_matches("./").trim_end_matches('/');
            pos += 512;
            if !path.is_empty() {
                match kind {
                    b'5' => {
                        self.mkdir_p(ROOT, path)?;
                    }
                    0 | b'0' => {
                        if let Some(i) = path.rfind('/') {
                            self.mkdir_p(ROOT, &path[..i])?;
                        }
                        let end = (pos + size).min(tar.len());
                        self.write_file(ROOT, path, &tar[pos..end])?;
                    }
                    _ => {}
                }
            }
            pos += size.div_ceil(512) * 512;
        }
        Ok(())
    }
}

fn cstr(b: &[u8]) -> &str {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    core::str::from_utf8(&b[..end]).unwrap_or("")
}

fn parse_octal(b: &[u8]) -> usize {
    let mut n = 0usize;
    for &c in b {
        if (b'0'..=b'7').contains(&c) {
            n = n * 8 + (c - b'0') as usize;
        } else if n > 0 {
            break;
        }
    }
    n
}
