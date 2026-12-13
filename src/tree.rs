//! The membership tree as the zone channel replays it (`channel.rs`): a Merkle tree of the
//! program's depth over Poseidon whose copies share every node they have in common.
//!
//! The channel keeps the trees after every entry it has not finalized, hundreds of them over a
//! registry that each batch changes by a leaf or two. Zerokit's tree owns its nodes, so a copy
//! is a megabyte at this depth whatever it holds. Here a copy is one pointer and a changed leaf
//! costs the nodes on its path (the depth, about a kilobyte): the nodes are immutable, a change
//! builds a new path and shares the rest. Same roots and proofs as Zerokit's tree, which the
//! registry mirror keeps (`registry.rs`).

use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
};

use anyhow::{Result, ensure};
use rln::prelude::{Fr, Hasher, PoseidonHash, RLNMerkleProof};
use rln_layouts::{LEAF_CAPACITY, MEMBERSHIP_TREE_DEPTH};

use crate::registry::fr_to_bytes_le;

/// The root of a subtree without a set leaf, by height: the empty leaf (zero) at 0, the empty
/// tree's root at the depth.
static EMPTY: LazyLock<Vec<Fr>> = LazyLock::new(|| {
    let mut roots = vec![Fr::default()];
    for height in 0..MEMBERSHIP_TREE_DEPTH {
        roots.push(Hasher::<PoseidonHash>::hash_pair(
            roots[height],
            roots[height],
        ));
    }
    roots
});

/// A set leaf (its value, no child) or the parent of at least one set leaf. A subtree without
/// a set leaf has no node.
struct Node {
    hash: Fr,
    left: Option<Arc<Self>>,
    right: Option<Arc<Self>>,
}

/// The root of the subtree of `node`, `height` above the leaves.
fn hash_of(node: Option<&Arc<Node>>, height: usize) -> Fr {
    node.map_or(EMPTY[height], |node| node.hash)
}

/// The subtree of `node`, `height` above the leaves, with the leaf at `index` set to `leaf`
/// (emptied by a zero): a new path down to the leaf, every other node shared with `node`.
fn with_leaf(node: Option<&Arc<Node>>, height: usize, index: u64, leaf: Fr) -> Option<Arc<Node>> {
    if height == 0 {
        return (leaf != Fr::default()).then(|| {
            Arc::new(Node {
                hash: leaf,
                left: None,
                right: None,
            })
        });
    }
    let (mut left, mut right) =
        node.map_or((None, None), |node| (node.left.clone(), node.right.clone()));
    let child = if (index >> (height - 1)) & 1 == 0 {
        &mut left
    } else {
        &mut right
    };
    *child = with_leaf(child.as_ref(), height - 1, index, leaf);
    if left.is_none() && right.is_none() {
        return None;
    }
    let hash = Hasher::<PoseidonHash>::hash_pair(
        hash_of(left.as_ref(), height - 1),
        hash_of(right.as_ref(), height - 1),
    );
    Some(Arc::new(Node { hash, left, right }))
}

/// The set leaves of the subtree of `node`, `height` above the leaves, into `leaves`;
/// `prefix` is the path from the root down to `node`.
fn collect_leaves(
    node: Option<&Arc<Node>>,
    height: usize,
    prefix: u64,
    leaves: &mut BTreeMap<u64, [u8; 32]>,
) {
    let Some(node) = node else {
        return;
    };
    if height == 0 {
        leaves.insert(prefix, fr_to_bytes_le(&node.hash));
        return;
    }
    collect_leaves(node.left.as_ref(), height - 1, prefix << 1, leaves);
    collect_leaves(node.right.as_ref(), height - 1, (prefix << 1) | 1, leaves);
}

/// One registry's membership tree (depth `MEMBERSHIP_TREE_DEPTH`, empty leaves zero). A copy
/// shares the whole tree; a change to either side leaves the other as it was.
#[derive(Clone, Default)]
pub struct SharedTree {
    root: Option<Arc<Node>>,
    /// One past the highest leaf ever set.
    end: u64,
}

impl SharedTree {
    pub fn root(&self) -> Fr {
        hash_of(self.root.as_ref(), MEMBERSHIP_TREE_DEPTH)
    }

    /// Sets the leaf at `index`; a zero leaf empties it.
    pub fn set(&mut self, index: u64, leaf: Fr) -> Result<()> {
        ensure!(
            index < LEAF_CAPACITY,
            "leaf index {index} is past the tree's {LEAF_CAPACITY} leaves"
        );
        self.root = with_leaf(self.root.as_ref(), MEMBERSHIP_TREE_DEPTH, index, leaf);
        self.end = self.end.max(index + 1);
        Ok(())
    }

    /// Empties the leaf at `index`. A leaf past the highest one ever set is refused, as
    /// Zerokit's tree refuses it, so a batch applies here exactly when it applied there.
    pub fn delete(&mut self, index: u64) -> Result<()> {
        ensure!(
            index < self.end,
            "leaf index {index} is past the last leaf set ({} set so far)",
            self.end
        );
        self.root = with_leaf(
            self.root.as_ref(),
            MEMBERSHIP_TREE_DEPTH,
            index,
            Fr::default(),
        );
        Ok(())
    }

    /// Every set leaf by index, in the 32-byte form of the batches.
    pub fn leaves(&self) -> BTreeMap<u64, [u8; 32]> {
        let mut leaves = BTreeMap::new();
        collect_leaves(self.root.as_ref(), MEMBERSHIP_TREE_DEPTH, 0, &mut leaves);
        leaves
    }

    /// The Merkle proof of the leaf at `index` at this tree's root, if the leaf is set: the
    /// leaf and the path from it up.
    pub fn proof(&self, index: u64) -> Option<([u8; 32], RLNMerkleProof)> {
        if index >= LEAF_CAPACITY {
            return None;
        }
        let mut node = self.root.as_ref();
        let mut path_elements = Vec::with_capacity(MEMBERSHIP_TREE_DEPTH);
        for height in (0..MEMBERSHIP_TREE_DEPTH).rev() {
            let (left, right) = {
                let parent = node?;
                (parent.left.as_ref(), parent.right.as_ref())
            };
            let (next, sibling) = if (index >> height) & 1 == 0 {
                (left, right)
            } else {
                (right, left)
            };
            path_elements.push(hash_of(sibling, height));
            node = next;
        }
        let leaf = node?.hash;
        path_elements.reverse();
        let path_index = (0..MEMBERSHIP_TREE_DEPTH)
            .map(|height| u8::from((index >> height) & 1 == 1))
            .collect();
        Some((
            fr_to_bytes_le(&leaf),
            RLNMerkleProof::new(path_elements, path_index),
        ))
    }

    /// How many nodes this tree holds that `other` does not share with it.
    #[cfg(test)]
    pub fn nodes_not_shared_with(&self, other: &Self) -> usize {
        fn count(node: Option<&Arc<Node>>, other: Option<&Arc<Node>>) -> usize {
            let Some(node) = node else {
                return 0;
            };
            if other.is_some_and(|other| Arc::ptr_eq(node, other)) {
                return 0;
            }
            1 + count(node.left.as_ref(), other.and_then(|o| o.left.as_ref()))
                + count(node.right.as_ref(), other.and_then(|o| o.right.as_ref()))
        }
        count(self.root.as_ref(), other.root.as_ref())
    }
}

#[cfg(test)]
mod test {
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use zerokit_utils::merkle_tree::ZerokitMerkleTree as _;

    use super::*;
    use crate::registry::{EMPTY_ROOT, empty_tree, proof_at};

    /// The empty tree is Zerokit's empty tree, with no leaf and no proof.
    #[test]
    fn test_the_empty_tree_is_zerokits() {
        let tree = SharedTree::default();
        assert_eq!(fr_to_bytes_le(&tree.root()), *EMPTY_ROOT);
        assert!(tree.leaves().is_empty());
        assert!(tree.proof(0).is_none());
        assert!(tree.proof(LEAF_CAPACITY).is_none());
    }

    /// Any sequence of inserts and removals, the edges of the tree included, leaves the same
    /// root, the same leaves and the same proofs as on Zerokit's tree, and a removal is
    /// refused here exactly when it is there.
    #[test]
    fn test_roots_and_proofs_are_zerokits() {
        let mut rng = StdRng::seed_from_u64(0x5eed);
        let mut ours = SharedTree::default();
        let mut theirs = empty_tree();
        // A few indexes hit again and again, so a leaf is set, replaced, emptied, emptied
        // twice; the last index of the tree comes late, so removals past the end happen first.
        let mut indexes: Vec<u64> = [0, 1, 2, LEAF_CAPACITY / 2 - 1, LEAF_CAPACITY / 2]
            .into_iter()
            .chain((0..10).map(|_| rng.gen_range(0..LEAF_CAPACITY)))
            .collect();
        let mut set: BTreeMap<u64, [u8; 32]> = BTreeMap::new();
        let mut refused = 0;
        for step in 0..300 {
            if step == 200 {
                indexes.push(LEAF_CAPACITY - 1);
            }
            let index = indexes[rng.gen_range(0..indexes.len())];
            let position = usize::try_from(index).unwrap();
            if rng.gen_bool(0.3) {
                let removed = ours.delete(index).is_ok();
                assert_eq!(removed, theirs.delete(position).is_ok(), "step {step}");
                refused += usize::from(!removed);
                set.remove(&index);
            } else {
                // A zero leaf now and then: set, and empty all the same.
                let leaf = Fr::from(rng.gen_range(0..10u64) * rng.gen_range(1..u64::MAX / 10));
                ours.set(index, leaf).unwrap();
                theirs.set(position, leaf).unwrap();
                if leaf == Fr::default() {
                    set.remove(&index);
                } else {
                    set.insert(index, fr_to_bytes_le(&leaf));
                }
            }
            assert_eq!(ours.root(), theirs.root(), "step {step}");
            assert_eq!(ours.leaves(), set, "step {step}");
            for index in &indexes {
                assert_eq!(
                    ours.proof(*index),
                    proof_at(&theirs, *index),
                    "step {step}, leaf {index}"
                );
            }
        }
        assert!(refused > 0 && set.len() > 5);
        // Every leaf emptied again: the empty tree, holding no node.
        for index in set.keys() {
            ours.delete(*index).unwrap();
        }
        assert_eq!(fr_to_bytes_le(&ours.root()), *EMPTY_ROOT);
        assert_eq!(ours.nodes_not_shared_with(&SharedTree::default()), 0);
    }

    /// A leaf past the tree's capacity is refused, and the tree is left as it was.
    #[test]
    fn test_a_leaf_past_the_capacity_is_refused() {
        let mut tree = SharedTree::default();
        tree.set(7, Fr::from(1u64)).unwrap();
        let root = tree.root();
        assert!(tree.set(LEAF_CAPACITY, Fr::from(2u64)).is_err());
        assert!(tree.delete(LEAF_CAPACITY).is_err());
        // So is a removal past the last leaf set; one before it, of an empty leaf, changes
        // nothing.
        assert!(tree.delete(8).is_err());
        tree.delete(6).unwrap();
        assert_eq!(tree.root(), root);
    }

    /// A copy costs nothing, a changed leaf the nodes on its path; the original keeps its
    /// root, its leaves and its proofs.
    #[test]
    fn test_a_copy_shares_every_node_but_the_changed_path() {
        let mut base = SharedTree::default();
        for index in 0..64 {
            base.set(index, Fr::from(index + 1)).unwrap();
        }
        let (root, proof) = (base.root(), base.proof(3));
        let mut next = base.clone();
        assert_eq!(next.nodes_not_shared_with(&base), 0);
        next.set(64, Fr::from(100u64)).unwrap();
        // The new leaf and the nodes above it, up to the root.
        assert_eq!(next.nodes_not_shared_with(&base), MEMBERSHIP_TREE_DEPTH + 1);
        next.delete(3).unwrap();
        assert_ne!(next.root(), root);
        assert!(next.proof(3).is_none());
        assert_eq!(base.root(), root);
        assert_eq!(base.proof(3), proof);
        assert_eq!(base.leaves().len(), 64);
    }
}
