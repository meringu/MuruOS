//! A sorted table on the disk: a B+ tree whose nodes are copied when they change
//!
//! Changed nodes stay in memory until `save` writes them. What they replace goes to `dead`.

use crate::bytes::{Reader, Writer};
use crate::files::{contents, is_contents, Contents};
use crate::store::{Ptr, Store, PTR, SEALED_PTR, UNIT};
use crate::{Error, Result};
use alloc::boxed::Box;
use alloc::vec::Vec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub id: u64,
    pub kind: u8,
    pub at: u64,
}

const KEY: usize = 17;
/// The longest value. At least three fit into a node.
pub const VALUE: usize = 1280;
const HEAD: usize = 3;

impl Key {
    pub fn new(id: u64, kind: u8, at: u64) -> Key {
        Key { id, kind, at }
    }
    pub fn read(r: &mut Reader) -> Result<Key> {
        Ok(Key { id: r.u64()?, kind: r.u8()?, at: r.u64()? })
    }
    pub fn write(&self, out: &mut Vec<u8>) {
        out.u64(self.id);
        out.u8(self.kind);
        out.u64(self.at);
    }
    /// The least key after this one
    pub fn next(&self) -> Option<Key> {
        if let Some(at) = self.at.checked_add(1) {
            return Some(Key { at, ..*self });
        }
        if let Some(kind) = self.kind.checked_add(1) {
            return Some(Key { kind, at: 0, ..*self });
        }
        Some(Key { id: self.id.checked_add(1)?, kind: 0, at: 0 })
    }
}

enum Child {
    Disk(Ptr),
    Memory(Box<Node>),
}

enum Node {
    Leaf(Vec<(Key, Vec<u8>)>),
    /// Each child with the least key that it can have
    Branch(Vec<(Key, Child)>),
}

/// A node as it is on the disk: whether it is a leaf, how many items it has, where each one ends, and the items.
struct Page<'a>(&'a [u8]);

impl<'a> Page<'a> {
    fn is_leaf(&self) -> bool {
        self.0.first() == Some(&1)
    }
    fn len(&self) -> usize {
        self.0.get(1..3).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as usize)
    }
    fn item(&self, i: usize) -> Result<(Key, &'a [u8])> {
        let n = self.len();
        let end = |i: usize| -> Result<usize> {
            let at = HEAD + 2 * i;
            let b = self.0.get(at..at + 2).ok_or(Error::Damaged)?;
            Ok(u16::from_le_bytes([b[0], b[1]]) as usize)
        };
        let from = if i == 0 { HEAD + 2 * n } else { end(i - 1)? };
        let mut r = Reader(self.0.get(from..end(i)?).ok_or(Error::Damaged)?);
        Ok((Key::read(&mut r)?, r.0))
    }
    /// The number of keys that are less than this one, or not more
    fn before(&self, key: &Key, or_same: bool) -> Result<usize> {
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let middle = (low + high) / 2;
            let other = self.item(middle)?.0;
            if other < *key || or_same && other == *key {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }
}

/// The blocks that a node points to, and whether each is a node too
pub(crate) fn below(data: &[u8]) -> Result<Vec<(Ptr, bool)>> {
    let page = Page(data);
    let mut out = Vec::new();
    for i in 0..page.len() {
        let (key, value) = page.item(i)?;
        if !page.is_leaf() {
            out.push((Ptr::read(&mut Reader(value))?, true));
        } else if is_contents(&key) {
            if let Contents::At(all) = contents(value)? {
                out.extend(all.into_iter().map(|ptr| (ptr, false)));
            }
        }
    }
    Ok(out)
}

impl Node {
    fn read(data: &[u8]) -> Result<Node> {
        let page = Page(data);
        let items = (0..page.len()).map(|i| page.item(i));
        Ok(if page.is_leaf() {
            Node::Leaf(items.map(|item| item.map(|(k, v)| (k, v.to_vec()))).collect::<Result<_>>()?)
        } else {
            Node::Branch(
                items
                    .map(|i| i.and_then(|(k, v)| Ok((k, Child::Disk(Ptr::read(&mut Reader(v))?)))))
                    .collect::<Result<_>>()?,
            )
        })
    }

    fn len(&self) -> usize {
        match self {
            Node::Leaf(items) => items.len(),
            Node::Branch(children) => children.len(),
        }
    }

    /// How many bytes it takes
    fn size(&self, key: u32) -> usize {
        let ptr = if key == 0 { PTR } else { SEALED_PTR };
        HEAD + match self {
            Node::Leaf(items) => items.iter().map(|(_, v)| 2 + KEY + v.len()).sum::<usize>(),
            Node::Branch(children) => children.len() * (2 + KEY + ptr),
        }
    }

    fn first(&self) -> Option<Key> {
        match self {
            Node::Leaf(items) => items.first().map(|i| i.0),
            Node::Branch(children) => children.first().map(|c| c.0),
        }
    }

    /// Makes two nodes of one that is too large. If it grew at its end, the first one stays full.
    fn split(&mut self, at_end: bool, key: u32) -> Option<(Key, Node)> {
        if self.size(key) <= room(key) {
            return None;
        }
        let n = self.len();
        let at = match self {
            _ if at_end => n - 1,
            Node::Branch(_) => n / 2,
            Node::Leaf(items) => {
                let half = UNIT / 2;
                let mut size = 0;
                let sum = |(_, v): &(Key, Vec<u8>)| {
                    size += 2 + KEY + v.len();
                    size > half
                };
                items.iter().position(sum).map_or(n / 2, |i| i + 1).clamp(1, n - 1)
            }
        };
        let right = match self {
            Node::Leaf(items) => Node::Leaf(items.split_off(at)),
            Node::Branch(children) => Node::Branch(children.split_off(at)),
        };
        Some((right.first()?, right))
    }

    fn join(&mut self, right: Node) {
        match (self, right) {
            (Node::Leaf(a), Node::Leaf(b)) => a.extend(b),
            (Node::Branch(a), Node::Branch(b)) => a.extend(b),
            _ => unreachable!("neighbours are at the same height"),
        }
    }
}

/// The size of a node. An encrypted one also needs the sizes of its parts, and says where its pointers were.
fn room(key: u32) -> usize {
    if key == 0 {
        UNIT
    } else {
        UNIT - 64
    }
}

/// Which child has a key
fn child_for<T>(children: &[(Key, T)], key: &Key) -> usize {
    children.partition_point(|c| c.0 <= *key).saturating_sub(1)
}

pub struct Tree {
    root: Option<Child>,
    /// The number of the key that its blocks are encrypted with, or 0
    key: u32,
    /// Blocks that the tree doesn't need any more
    pub dead: Vec<Ptr>,
    /// How many nodes `save` has to write, at most
    pub changed: usize,
}

type Item = (Key, Vec<u8>);

impl Tree {
    pub fn new(root: Option<Ptr>, key: u32) -> Tree {
        Tree { root: root.map(Child::Disk), key, dead: Vec::new(), changed: 0 }
    }

    pub fn get(&self, store: &mut Store, key: &Key) -> Result<Option<Vec<u8>>> {
        Ok(self.after(store, key)?.filter(|(k, _)| k == key).map(|(_, v)| v))
    }

    /// The first item that isn't before a key
    pub fn after(&self, store: &mut Store, key: &Key) -> Result<Option<Item>> {
        self.root.as_ref().map_or(Ok(None), |root| after(store, root, key))
    }

    /// The last item that isn't after a key
    pub fn before(&self, store: &mut Store, key: &Key) -> Result<Option<Item>> {
        self.root.as_ref().map_or(Ok(None), |root| before(store, root, key))
    }

    pub fn put(&mut self, store: &mut Store, key: Key, value: Vec<u8>) -> Result<()> {
        assert!(value.len() <= VALUE);
        let mut root = match self.root.take() {
            None => {
                self.changed += 1;
                Box::new(Node::Leaf(Vec::new()))
            }
            Some(root) => match own(store, root, &mut self.dead, &mut self.changed) {
                Ok(node) => node,
                Err((root, e)) => {
                    self.root = Some(root);
                    return Err(e);
                }
            },
        };
        let result = put(store, &mut root, key, value, self.key, &mut self.dead, &mut self.changed);
        let (root, result) = match result {
            Ok(Some((right_key, right))) => {
                self.changed += 2;
                let left_key = root.first().expect("half of a node has something");
                let children =
                    alloc::vec![(left_key, Child::Memory(root)), (right_key, Child::Memory(Box::new(right)))];
                (Box::new(Node::Branch(children)), Ok(()))
            }
            Ok(None) => (root, Ok(())),
            Err(e) => (root, Err(e)),
        };
        self.root = Some(Child::Memory(root));
        result
    }

    /// Removes a key, and says whether it was there.
    pub fn remove(&mut self, store: &mut Store, key: &Key) -> Result<bool> {
        if self.get(store, key)?.is_none() {
            return Ok(false);
        }
        let root = self.root.take().expect("it has the key");
        let mut root = match own(store, root, &mut self.dead, &mut self.changed) {
            Ok(node) => node,
            Err((root, e)) => {
                self.root = Some(root);
                return Err(e);
            }
        };
        let result = remove(store, &mut root, key, self.key, &mut self.dead, &mut self.changed);
        self.root = match *root {
            Node::Branch(ref mut children) if children.len() == 1 => children.pop().map(|c| c.1),
            _ if root.len() == 0 => None,
            _ => Some(Child::Memory(root)),
        };
        result.map(|_| true)
    }

    /// Writes all changed nodes, and gives the place of the first.
    pub fn save(&mut self, store: &mut Store) -> Result<Option<Ptr>> {
        self.changed = 0;
        self.root.as_mut().map(|root| save(store, root, self.key)).transpose()
    }
}

/// Takes a child into memory, to change it.
fn own(
    store: &mut Store,
    child: Child,
    dead: &mut Vec<Ptr>,
    changed: &mut usize,
) -> core::result::Result<Box<Node>, (Child, Error)> {
    match child {
        Child::Memory(node) => Ok(node),
        Child::Disk(ptr) => match store.read(&ptr).and_then(|data| Node::read(&data)) {
            Ok(node) => {
                dead.push(ptr);
                *changed += 1;
                Ok(Box::new(node))
            }
            Err(e) => Err((Child::Disk(ptr), e)),
        },
    }
}

/// The same for a child that stays where it is
fn own_in_place<'a>(
    store: &mut Store,
    child: &'a mut Child,
    dead: &mut Vec<Ptr>,
    changed: &mut usize,
) -> Result<&'a mut Node> {
    if let Child::Disk(ptr) = child {
        let node = own(store, Child::Disk(*ptr), dead, changed).map_err(|e| e.1)?;
        *child = Child::Memory(node);
    }
    match child {
        Child::Memory(node) => Ok(node),
        Child::Disk(_) => unreachable!("it was just read"),
    }
}

fn after(store: &mut Store, child: &Child, key: &Key) -> Result<Option<Item>> {
    match child {
        Child::Disk(ptr) => {
            let data = store.read(ptr)?;
            let page = Page(&data);
            if page.is_leaf() {
                let i = page.before(key, false)?;
                return if i < page.len() { page.item(i).map(|(k, v)| Some((k, v.to_vec()))) } else { Ok(None) };
            }
            for i in page.before(key, true)?.saturating_sub(1)..page.len() {
                let next = Child::Disk(Ptr::read(&mut Reader(page.item(i)?.1))?);
                if let Some(found) = after(store, &next, key)? {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        }
        Child::Memory(node) => match &**node {
            Node::Leaf(items) => Ok(items.get(items.partition_point(|i| i.0 < *key)).cloned()),
            Node::Branch(children) => {
                for (_, next) in &children[child_for(children, key)..] {
                    if let Some(found) = after(store, next, key)? {
                        return Ok(Some(found));
                    }
                }
                Ok(None)
            }
        },
    }
}

fn before(store: &mut Store, child: &Child, key: &Key) -> Result<Option<Item>> {
    match child {
        Child::Disk(ptr) => {
            let data = store.read(ptr)?;
            let page = Page(&data);
            let n = page.before(key, true)?;
            if page.is_leaf() {
                return if n > 0 { page.item(n - 1).map(|(k, v)| Some((k, v.to_vec()))) } else { Ok(None) };
            }
            for i in (0..n).rev() {
                let next = Child::Disk(Ptr::read(&mut Reader(page.item(i)?.1))?);
                if let Some(found) = before(store, &next, key)? {
                    return Ok(Some(found));
                }
            }
            Ok(None)
        }
        Child::Memory(node) => match &**node {
            Node::Leaf(items) => Ok(items[..items.partition_point(|i| i.0 <= *key)].last().cloned()),
            Node::Branch(children) => {
                for (_, next) in children[..children.partition_point(|c| c.0 <= *key)].iter().rev() {
                    if let Some(found) = before(store, next, key)? {
                        return Ok(Some(found));
                    }
                }
                Ok(None)
            }
        },
    }
}

/// Gives the second half if the node became too large.
fn put(
    store: &mut Store,
    node: &mut Node,
    key: Key,
    value: Vec<u8>,
    seal: u32,
    dead: &mut Vec<Ptr>,
    changed: &mut usize,
) -> Result<Option<(Key, Node)>> {
    let at_end = match node {
        Node::Leaf(items) => match items.binary_search_by(|i| i.0.cmp(&key)) {
            Ok(i) => {
                items[i].1 = value;
                false
            }
            Err(i) => {
                items.insert(i, (key, value));
                i + 1 == items.len()
            }
        },
        Node::Branch(children) => {
            let i = child_for(children, &key);
            let child = own_in_place(store, &mut children[i].1, dead, changed)?;
            let half = put(store, child, key, value, seal, dead, changed)?;
            children[i].0 = children[i].0.min(key);
            let last = i + 1 == children.len();
            if let Some((k, right)) = half {
                *changed += 1;
                children.insert(i + 1, (k, Child::Memory(Box::new(right))));
            }
            last
        }
    };
    Ok(node.split(at_end, seal))
}

fn remove(
    store: &mut Store,
    node: &mut Node,
    key: &Key,
    seal: u32,
    dead: &mut Vec<Ptr>,
    changed: &mut usize,
) -> Result<()> {
    let children = match node {
        Node::Leaf(items) => {
            if let Ok(i) = items.binary_search_by(|i| i.0.cmp(key)) {
                items.remove(i);
            }
            return Ok(());
        }
        Node::Branch(children) => children,
    };
    let i = child_for(children, key);
    let child = own_in_place(store, &mut children[i].1, dead, changed)?;
    remove(store, child, key, seal, dead, changed)?;
    let size = child.size(seal);
    if child.len() == 0 {
        children.remove(i);
    } else if size < UNIT / 4 && children.len() > 1 {
        // Joins it with a neighbour if there is room. The key is removed already, so a neighbour that can't be read stays.
        let left = if i > 0 { i - 1 } else { 0 };
        let other = if i > 0 { left } else { 1 };
        if let Ok(other) = own_in_place(store, &mut children[other].1, dead, changed) {
            if other.size(seal) + size <= UNIT * 3 / 4 {
                let Child::Memory(right) = children.remove(left + 1).1 else { unreachable!("both are in memory") };
                let Child::Memory(left) = &mut children[left].1 else { unreachable!("both are in memory") };
                left.join(*right);
            }
        }
    }
    Ok(())
}

fn save(store: &mut Store, child: &mut Child, seal: u32) -> Result<Ptr> {
    let node = match child {
        Child::Disk(ptr) => return Ok(*ptr),
        Child::Memory(node) => node,
    };
    let mut items: Vec<(Key, Vec<u8>)> = Vec::new();
    let leaf = match &mut **node {
        Node::Leaf(own) => {
            items = core::mem::take(own);
            true
        }
        Node::Branch(children) => {
            for (key, child) in children {
                let mut value = Vec::new();
                save(store, child, seal)?.write(&mut value);
                items.push((*key, value));
            }
            false
        }
    };
    let data = page(leaf, &items);
    let written = if seal == 0 {
        store.write(&data, 0)
    } else {
        without_pointers(leaf, &items).and_then(|(text, inner)| store.write_node(&data, &text, &inner, seal))
    };
    match written {
        Ok(ptr) => {
            *child = Child::Disk(ptr);
            Ok(ptr)
        }
        Err(e) => {
            // As it was, to try again later.
            if let Node::Leaf(own) = &mut **node {
                *own = items;
            }
            Err(e)
        }
    }
}

fn page(leaf: bool, items: &[Item]) -> Vec<u8> {
    let mut data = Vec::with_capacity(UNIT);
    data.u8(leaf as u8);
    data.u16(items.len() as u16);
    let mut end = HEAD + 2 * items.len();
    for (_, value) in items {
        end += KEY + value.len();
        data.u16(end as u16);
    }
    for (key, value) in items {
        key.write(&mut data);
        data.extend_from_slice(value);
    }
    data
}

/// What the value of an item starts with, if the rest of it are pointers
fn before_pointers(leaf: bool, key: &Key, value: &[u8]) -> Option<usize> {
    match (leaf, value.first()) {
        (false, _) => Some(0),
        (true, Some(1)) if is_contents(key) => Some(1),
        _ => None,
    }
}

/// A node with the number of its pointers in the place of each, and the pointers
fn without_pointers(leaf: bool, items: &[Item]) -> Result<(Vec<u8>, Vec<Ptr>)> {
    let mut all = Vec::new();
    let mut short = Vec::new();
    for (key, value) in items {
        let Some(start) = before_pointers(leaf, key, value) else {
            short.push((*key, value.clone()));
            continue;
        };
        let (mut r, before) = (Reader(&value[start..]), all.len());
        while !r.0.is_empty() {
            all.push(Ptr::read(&mut r)?);
        }
        let mut value = value[..start].to_vec();
        value.u8((all.len() - before) as u8);
        short.push((*key, value));
    }
    Ok((page(leaf, &short), all))
}

/// The opposite
pub fn with_pointers(text: &[u8], all: &[Ptr]) -> Option<Vec<u8>> {
    let short = Page(text);
    let leaf = short.is_leaf();
    let mut all = all.iter();
    let mut items = Vec::new();
    for i in 0..short.len() {
        let (key, value) = short.item(i).ok()?;
        let mut long = value.to_vec();
        if let Some(start) = before_pointers(leaf, &key, value) {
            let n = *value.get(start)?;
            long.truncate(start);
            for _ in 0..n {
                all.next()?.write(&mut long);
            }
        }
        items.push((key, long));
    }
    all.next().is_none().then(|| page(leaf, &items))
}

/// The value of a key in a tree on the disk
pub fn find(store: &mut Store, root: &Ptr, key: &Key) -> Result<Option<Vec<u8>>> {
    Ok(after(store, &Child::Disk(*root), key)?.filter(|(k, _)| k == key).map(|(_, v)| v))
}

/// The first item that isn't before a key, without the nodes that another tree has too
pub fn after_own(store: &mut Store, node: &Ptr, other: Option<&Ptr>, key: &Key) -> Result<Option<Item>> {
    let data = store.read(node)?;
    let page = Page(&data);
    if let Some(other) = other.filter(|_| page.len() > 0) {
        if has(store, other, node, &page.item(0)?.0)? {
            return Ok(None);
        }
    }
    if page.is_leaf() {
        let i = page.before(key, false)?;
        return if i < page.len() { page.item(i).map(|(k, v)| Some((k, v.to_vec()))) } else { Ok(None) };
    }
    for i in page.before(key, true)?.saturating_sub(1)..page.len() {
        let (least, value) = page.item(i)?;
        let next = Ptr::read(&mut Reader(value))?;
        // Most of the time this finds it without reading the node.
        if other.map_or(Ok(false), |other| has(store, other, &next, &least))? {
            continue;
        }
        if let Some(found) = after_own(store, &next, other, key)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Whether a node is on the way to a key
fn has(store: &mut Store, tree: &Ptr, node: &Ptr, key: &Key) -> Result<bool> {
    let mut at = *tree;
    loop {
        if (at.at, at.birth) == (node.at, node.birth) {
            return Ok(true);
        }
        let data = store.read(&at)?;
        let page = Page(&data);
        // What is below a node is never newer.
        if page.is_leaf() || at.birth < node.birth {
            return Ok(false);
        }
        at = Ptr::read(&mut Reader(page.item(page.before(key, true)?.saturating_sub(1))?.1))?;
    }
}

type Visit<'a> = dyn FnMut(&mut Store, &Ptr, Option<(Key, &[u8])>) -> Result<()> + 'a;

/// Visits a block and all below it that are newer than a commit. `f` also gets the items of leaves.
pub fn walk(store: &mut Store, ptr: &Ptr, since: u64, f: &mut Visit) -> Result<()> {
    if ptr.birth <= since {
        return Ok(());
    }
    f(store, ptr, None)?;
    let data = store.read(ptr)?;
    let page = Page(&data);
    for i in 0..page.len() {
        let (key, value) = page.item(i)?;
        if page.is_leaf() {
            f(store, ptr, Some((key, value)))?;
        } else {
            walk(store, &Ptr::read(&mut Reader(value))?, since, f)?;
        }
    }
    Ok(())
}
