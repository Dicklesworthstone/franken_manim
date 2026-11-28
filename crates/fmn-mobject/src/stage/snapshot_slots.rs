//! Persistent, densely indexed arena captures. A changed slot copies only its
//! bounded radix path; old snapshots keep every generation and entry intact.
//! Iteration stays in slot order and does not allocate or recurse per entry.

use std::ops::{Index, IndexMut};
use std::rc::Rc;

use super::SnapshotEntry;

pub(super) type SnapshotSlot = (u32, Option<SnapshotEntry>);
const BITS: usize = 5;
const WIDTH: usize = 1 << BITS;
const MASK: usize = WIDTH - 1;
const MAX_DEPTH: usize = (usize::BITS as usize).div_ceil(BITS);

enum Node {
    Leaf(Vec<SnapshotSlot>),
    Branch(Vec<Rc<Node>>),
}

impl Clone for Node {
    fn clone(&self) -> Self {
        // Preserve the bounded page capacity after CoW. Vec's ordinary clone
        // keeps only len capacity; a later append could then grow beyond WIDTH
        // and invalidate the decoder's exact per-page allocation bound.
        match self {
            Self::Leaf(slots) => {
                let mut copied = Vec::with_capacity(WIDTH);
                copied.extend_from_slice(slots);
                Self::Leaf(copied)
            }
            Self::Branch(children) => {
                let mut copied = Vec::with_capacity(WIDTH);
                copied.extend_from_slice(children);
                Self::Branch(copied)
            }
        }
    }
}

impl Node {
    fn empty(height: usize) -> Self {
        if height == 0 {
            Self::Leaf(Vec::with_capacity(WIDTH))
        } else {
            Self::Branch(Vec::with_capacity(WIDTH))
        }
    }

    fn get(&self, index: usize, height: usize) -> &SnapshotSlot {
        match self {
            Self::Leaf(slots) => &slots[index & MASK],
            Self::Branch(children) => {
                children[(index >> (height * BITS)) & MASK].get(index, height - 1)
            }
        }
    }

    fn get_mut(&mut self, index: usize, height: usize) -> &mut SnapshotSlot {
        match self {
            Self::Leaf(slots) => &mut slots[index & MASK],
            Self::Branch(children) => {
                Rc::make_mut(&mut children[(index >> (height * BITS)) & MASK])
                    .get_mut(index, height - 1)
            }
        }
    }

    fn push(&mut self, index: usize, height: usize, slot: SnapshotSlot) {
        match self {
            Self::Leaf(slots) => slots.push(slot),
            Self::Branch(children) => {
                let child = (index >> (height * BITS)) & MASK;
                if child == children.len() {
                    children.push(Rc::new(Self::empty(height - 1)));
                }
                Rc::make_mut(&mut children[child]).push(index, height - 1, slot);
            }
        }
    }
}

/// The slot table only. Per-entry metadata and record storage have their own
/// existing CoW rules, including eager isolation while record views are live.
#[derive(Clone, Default)]
pub(crate) struct SnapshotSlots {
    root: Option<Rc<Node>>,
    len: usize,
    height: usize,
}

impl SnapshotSlots {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn get(&self, index: usize) -> Option<&SnapshotSlot> {
        (index < self.len).then(|| {
            self.root
                .as_ref()
                .expect("nonempty table")
                .get(index, self.height)
        })
    }

    pub(super) fn push(&mut self, slot: SnapshotSlot) {
        if self.root.is_none() {
            self.root = Some(Rc::new(Node::empty(0)));
        } else if ((self.height + 1) * BITS) < usize::BITS as usize
            && self.len == (1_usize << ((self.height + 1) * BITS))
        {
            let mut children = Vec::with_capacity(WIDTH);
            children.push(self.root.take().expect("existing root"));
            self.root = Some(Rc::new(Node::Branch(children)));
            self.height += 1;
        }
        Rc::make_mut(self.root.as_mut().expect("installed root")).push(self.len, self.height, slot);
        self.len = self
            .len
            .checked_add(1)
            .expect("snapshot slot count overflow");
    }

    pub(crate) fn iter(&self) -> Iter<'_> {
        let mut iter = Iter {
            branches: std::array::from_fn(|_| None),
            depth: 0,
            leaf: [].iter(),
            remaining: self.len,
        };
        if let Some(root) = &self.root {
            iter.descend(root);
        }
        iter
    }

    /// Worst-case owned radix storage, including partially filled pages, Vec
    /// capacity and Rc counters. Decode also charges its temporary flat table;
    /// conversion must not hide a second allocation behind the old budget.
    pub(crate) fn allocation_bytes(len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        let overhead = std::mem::size_of::<Node>() + 2 * std::mem::size_of::<usize>();
        let mut nodes = len.div_ceil(WIDTH);
        let mut bytes =
            nodes.saturating_mul(overhead + WIDTH * std::mem::size_of::<SnapshotSlot>());
        while nodes > 1 {
            nodes = nodes.div_ceil(WIDTH);
            bytes = bytes.saturating_add(
                nodes.saturating_mul(overhead + WIDTH * std::mem::size_of::<Rc<Node>>()),
            );
        }
        bytes
    }

    #[cfg(test)]
    pub(super) fn shares_root(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (Some(left), Some(right)) => Rc::ptr_eq(left, right),
            (None, None) => true,
            _ => false,
        }
    }

    #[cfg(test)]
    pub(super) fn node_count(&self) -> usize {
        fn count(node: &Node) -> usize {
            match node {
                Node::Leaf(_) => 1,
                Node::Branch(children) => {
                    1 + children.iter().map(|child| count(child)).sum::<usize>()
                }
            }
        }
        self.root.as_ref().map_or(0, |root| count(root))
    }

    #[cfg(test)]
    pub(super) fn shared_nodes(&self, other: &Self) -> usize {
        fn shared(left: &Rc<Node>, right: &Rc<Node>) -> usize {
            let same = usize::from(Rc::ptr_eq(left, right));
            match (left.as_ref(), right.as_ref()) {
                (Node::Branch(a), Node::Branch(b)) => {
                    same + a.iter().zip(b).map(|(a, b)| shared(a, b)).sum::<usize>()
                }
                _ => same,
            }
        }
        match (&self.root, &other.root) {
            (Some(a), Some(b)) if self.height == other.height => shared(a, b),
            _ => 0,
        }
    }
}

impl Index<usize> for SnapshotSlots {
    type Output = SnapshotSlot;
    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("snapshot slot index out of bounds")
    }
}

impl IndexMut<usize> for SnapshotSlots {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        assert!(index < self.len, "snapshot slot index out of bounds");
        Rc::make_mut(self.root.as_mut().expect("nonempty table")).get_mut(index, self.height)
    }
}

impl FromIterator<SnapshotSlot> for SnapshotSlots {
    fn from_iter<T: IntoIterator<Item = SnapshotSlot>>(iter: T) -> Self {
        let mut slots = Self::default();
        for slot in iter {
            slots.push(slot);
        }
        slots
    }
}

impl From<Vec<SnapshotSlot>> for SnapshotSlots {
    fn from(slots: Vec<SnapshotSlot>) -> Self {
        slots.into_iter().collect()
    }
}

pub(crate) struct Iter<'a> {
    branches: [Option<std::slice::Iter<'a, Rc<Node>>>; MAX_DEPTH],
    depth: usize,
    leaf: std::slice::Iter<'a, SnapshotSlot>,
    remaining: usize,
}

impl<'a> Iter<'a> {
    fn descend(&mut self, mut node: &'a Node) {
        loop {
            match node {
                Node::Leaf(slots) => {
                    self.leaf = slots.iter();
                    return;
                }
                Node::Branch(children) => {
                    let mut children = children.iter();
                    node = children.next().expect("nonempty radix branch");
                    self.branches[self.depth] = Some(children);
                    self.depth += 1;
                }
            }
        }
    }
}

impl<'a> Iterator for Iter<'a> {
    type Item = &'a SnapshotSlot;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(slot) = self.leaf.next() {
                self.remaining -= 1;
                return Some(slot);
            }
            if self.depth == 0 {
                return None;
            }
            if let Some(node) = self.branches[self.depth - 1]
                .as_mut()
                .and_then(Iterator::next)
            {
                self.descend(node);
            } else {
                self.depth -= 1;
                self.branches[self.depth] = None;
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Iter<'_> {}
impl std::iter::FusedIterator for Iter<'_> {}

impl<'a> IntoIterator for &'a SnapshotSlots {
    type Item = &'a SnapshotSlot;
    type IntoIter = Iter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub(crate) struct IntoIter {
    pending: Vec<Rc<Node>>,
    leaf: std::vec::IntoIter<SnapshotSlot>,
    remaining: usize,
}

impl Iterator for IntoIter {
    type Item = SnapshotSlot;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(slot) = self.leaf.next() {
                self.remaining -= 1;
                return Some(slot);
            }
            match Rc::unwrap_or_clone(self.pending.pop()?) {
                Node::Leaf(slots) => self.leaf = slots.into_iter(),
                Node::Branch(children) => self.pending.extend(children.into_iter().rev()),
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for IntoIter {}
impl std::iter::FusedIterator for IntoIter {}

impl IntoIterator for SnapshotSlots {
    type Item = SnapshotSlot;
    type IntoIter = IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        IntoIter {
            pending: self.root.into_iter().collect(),
            leaf: Vec::new().into_iter(),
            remaining: self.len,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_and_iteration_preserve_every_slot_across_radix_boundaries() {
        for len in [
            0,
            1,
            WIDTH - 1,
            WIDTH,
            WIDTH + 1,
            WIDTH * WIDTH,
            WIDTH * WIDTH + 1,
            40_000,
        ] {
            let slots: SnapshotSlots = (0..len).map(|index| (index as u32, None)).collect();
            assert_eq!(slots.len(), len);
            assert!(slots.get(len).is_none());
            let mut iter = slots.iter();
            for index in 0..len {
                assert_eq!(iter.len(), len - index);
                assert_eq!(iter.next().unwrap().0, index as u32);
                assert_eq!(slots[index].0, index as u32);
            }
            assert!(iter.next().is_none());
            assert!(iter.next().is_none());
            let copied = slots.clone();
            assert!(copied.shares_root(&slots));
            for (index, (generation, _)) in copied.into_iter().enumerate() {
                assert_eq!(generation, index as u32);
            }
            for (index, (generation, _)) in slots.into_iter().enumerate() {
                assert_eq!(generation, index as u32);
            }
        }
    }

    #[test]
    fn sparse_changes_copy_only_the_radix_path() {
        let original: SnapshotSlots = (0..40_000).map(|index| (index, None)).collect();
        let mut changed = original.clone();
        changed[1_038].0 = 99;
        assert_eq!(original[1_038].0, 1_038);
        assert_eq!(changed[1_038].0, 99);
        assert_eq!(
            original.node_count() - original.shared_nodes(&changed),
            original.height + 1
        );
        let shared_after_first = original.shared_nodes(&changed);
        changed[1_039].0 = 100;
        assert_eq!(original.shared_nodes(&changed), shared_after_first);
        changed[39_999].0 = 101;
        assert!(
            original.node_count() - original.shared_nodes(&changed) <= 2 * (original.height + 1)
        );
        let appended = changed.len();
        changed.push((7, None));
        assert_eq!(changed[appended].0, 7);
        assert!(original.get(appended).is_none());
    }

    #[test]
    fn allocation_bound_covers_partial_pages_and_growth_after_copy_on_write() {
        fn allocated(node: &Node) -> usize {
            let overhead = std::mem::size_of::<Node>() + 2 * std::mem::size_of::<usize>();
            overhead
                + match node {
                    Node::Leaf(slots) => {
                        assert!(slots.capacity() <= WIDTH);
                        slots.capacity() * std::mem::size_of::<SnapshotSlot>()
                    }
                    Node::Branch(children) => {
                        assert!(children.capacity() <= WIDTH);
                        children.capacity() * std::mem::size_of::<Rc<Node>>()
                            + children.iter().map(|child| allocated(child)).sum::<usize>()
                    }
                }
        }
        assert_eq!(SnapshotSlots::allocation_bytes(0), 0);
        for len in [1, 17, 31, 32, 33, 1000, 1024, 1025] {
            let original: SnapshotSlots = (0..len).map(|index| (index as u32, None)).collect();
            let mut changed = original.clone();
            for _ in 0..40 {
                changed.push((1, None));
                assert!(
                    allocated(changed.root.as_ref().unwrap())
                        <= SnapshotSlots::allocation_bytes(changed.len())
                );
            }
            assert!(
                allocated(original.root.as_ref().unwrap())
                    <= SnapshotSlots::allocation_bytes(original.len())
            );
        }
    }
}
