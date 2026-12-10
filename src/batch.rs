//! Zone batch wire format (RFC "Batch format"), protobuf via `prost` derive macros. A batch
//! covers a span of LEZ blocks for every registry of the Zone channel and carries one entry per
//! tree the span changes, in increasing `tree_id` (bytes), then `tree_number`.

use std::collections::BTreeMap;

use prost::Message;

/// The registry's tree a leaf index is in: `leaf_index / 2^20`. The program gives a registry
/// `2^20` leaf indices, so every entry is of tree `0` and any other number names no tree.
pub const FIRST_TREE_NUMBER: u32 = 0;

#[derive(Clone, PartialEq, Message)]
pub struct Batch {
    #[prost(uint64, tag = "1")]
    pub from_lez_block_id: u64,
    #[prost(uint64, tag = "2")]
    pub to_lez_block_id: u64,
    /// One per tree the span changes: a heartbeat has none.
    #[prost(message, repeated, tag = "3")]
    pub entries: Vec<TreeEntry>,
}

/// The changes of one tree over the batch's span and the root they leave it at.
#[derive(Clone, PartialEq, Message)]
pub struct TreeEntry {
    /// 32 bytes: the registry.
    #[prost(bytes = "vec", tag = "1")]
    pub tree_id: Vec<u8>,
    #[prost(uint32, tag = "2")]
    pub tree_number: u32,
    /// In derivation-rule order.
    #[prost(message, repeated, tag = "3")]
    pub changes: Vec<Change>,
    /// 32 bytes, little-endian.
    #[prost(bytes = "vec", tag = "4")]
    pub root_after: Vec<u8>,
}

impl TreeEntry {
    /// The registry's `tree_id`, when the field is 32 bytes.
    pub fn tree(&self) -> Option<[u8; 32]> {
        self.tree_id.as_slice().try_into().ok()
    }

    /// The root the entry states, when the field is 32 bytes.
    pub fn root(&self) -> Option<[u8; 32]> {
        self.root_after.as_slice().try_into().ok()
    }
}

impl Batch {
    /// The entry of the registry `tree_id`, if the span changed its tree.
    pub fn entry(&self, tree_id: &[u8; 32]) -> Option<&TreeEntry> {
        self.entries
            .iter()
            .find(|entry| entry.tree_id.as_slice() == tree_id.as_slice())
    }

    /// How many changes the batch carries, over every tree.
    pub fn change_count(&self) -> usize {
        self.entries.iter().map(|entry| entry.changes.len()).sum()
    }

    /// The roots the batch states, for logs: `tree ab12cd34.. at ef567890..` per entry, or
    /// `no tree changed`.
    pub fn describe_roots(&self) -> String {
        if self.entries.is_empty() {
            return "no tree changed".into();
        }
        self.entries
            .iter()
            .map(|entry| {
                format!(
                    "tree {}.. at {}..",
                    hex::encode(entry.tree_id.get(..4).unwrap_or(&entry.tree_id)),
                    hex::encode(entry.root_after.get(..4).unwrap_or(&entry.root_after))
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// One-line description of the changes for logs: `no changes`, or per tree
    /// `tree ab12cd34..: Insert leaf 0 (..), Remove leaf 3`.
    pub fn describe_changes(&self) -> String {
        if self.entries.is_empty() {
            return "no changes".into();
        }
        self.entries
            .iter()
            .map(|entry| {
                format!(
                    "tree {}..: {}",
                    hex::encode(entry.tree_id.get(..4).unwrap_or(&entry.tree_id)),
                    entry
                        .changes
                        .iter()
                        .map(Change::describe)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// One change of one registry's tree, as the derivation makes it: the unit the node keeps
/// between a LEZ block and the batch that carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeChange {
    pub tree_id: [u8; 32],
    pub change: Change,
}

/// `changes` grouped per tree in increasing `tree_id`, each tree's changes in the order given:
/// the entries of a batch, less their roots.
pub fn group_by_tree(
    changes: impl IntoIterator<Item = TreeChange>,
) -> BTreeMap<[u8; 32], Vec<Change>> {
    let mut grouped: BTreeMap<[u8; 32], Vec<Change>> = BTreeMap::new();
    for TreeChange { tree_id, change } in changes {
        grouped.entry(tree_id).or_default().push(change);
    }
    grouped
}

#[derive(Clone, PartialEq, Message)]
pub struct Change {
    #[prost(oneof = "Kind", tags = "1, 2")]
    pub kind: Option<Kind>,
}

/// The two operations on the membership tree: a leaf set at an index, a leaf cleared.
#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Kind {
    #[prost(message, tag = "1")]
    Insert(Insert),
    #[prost(message, tag = "2")]
    Remove(Remove),
}

#[derive(Clone, PartialEq, Message)]
pub struct Insert {
    #[prost(uint64, tag = "1")]
    pub leaf_index: u64,
    /// 32 bytes, little-endian.
    #[prost(bytes = "vec", tag = "2")]
    pub rate_commitment: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Remove {
    #[prost(uint64, tag = "1")]
    pub leaf_index: u64,
}

impl Change {
    pub fn insert(leaf_index: u64, rate_commitment: Vec<u8>) -> Self {
        Self {
            kind: Some(Kind::Insert(Insert {
                leaf_index,
                rate_commitment,
            })),
        }
    }

    pub fn remove(leaf_index: u64) -> Self {
        Self {
            kind: Some(Kind::Remove(Remove { leaf_index })),
        }
    }

    /// One-line description for logs.
    pub fn describe(&self) -> String {
        match &self.kind {
            Some(Kind::Insert(i)) => format!(
                "Insert leaf {} ({}..)",
                i.leaf_index,
                hex::encode(&i.rate_commitment[..4])
            ),
            Some(Kind::Remove(r)) => format!("Remove leaf {}", r.leaf_index),
            None => "None".into(),
        }
    }
}

/// Batches of the tests' one registry (`lez::test_blocks::tree_id`).
#[cfg(test)]
impl Batch {
    /// A batch over `from..=to` whose one entry carries `changes` and states `root_after`; no
    /// entry when `changes` is empty (a heartbeat names no tree).
    pub fn of(from: u64, to: u64, changes: Vec<Change>, root_after: Vec<u8>) -> Self {
        let mut batch = Self {
            from_lez_block_id: from,
            to_lez_block_id: to,
            entries: vec![],
        };
        if !changes.is_empty() {
            batch.set_entry(changes, root_after);
        }
        batch
    }

    /// The one entry of the tests' registry, replaced: `changes` and the root it states.
    pub fn set_entry(&mut self, changes: Vec<Change>, root_after: Vec<u8>) {
        self.entries = vec![TreeEntry {
            tree_id: crate::lez::test_blocks::tree_id().to_vec(),
            tree_number: FIRST_TREE_NUMBER,
            changes,
            root_after,
        }];
    }

    /// The changes of the tests' registry: none when the batch has no entry for it.
    pub fn changes(&self) -> Vec<Change> {
        self.entry(&crate::lez::test_blocks::tree_id())
            .map(|entry| entry.changes.clone())
            .unwrap_or_default()
    }

    /// The root the batch states for the tests' registry: empty when it has no entry for it.
    pub fn root_after(&self) -> Vec<u8> {
        self.entry(&crate::lez::test_blocks::tree_id())
            .map(|entry| entry.root_after.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn leaf(n: u8) -> Vec<u8> {
        let mut bytes = [0u8; 32];
        bytes[0] = n;
        bytes.to_vec()
    }

    /// The bytes on the channel are the RFC's protobuf: a batch of one entry, field by field.
    #[test]
    fn test_the_wire_format_is_the_rfc_protobuf() {
        let batch = Batch {
            from_lez_block_id: 1,
            to_lez_block_id: 2,
            entries: vec![TreeEntry {
                tree_id: vec![0xAA; 32],
                tree_number: FIRST_TREE_NUMBER,
                changes: vec![Change::insert(5, vec![1; 32])],
                root_after: vec![0xBB; 32],
            }],
        };
        let expected = [
            // Batch: from_lez_block_id = 1, to_lez_block_id = 2, entries = 3 (108 bytes).
            "0801",
            "1002",
            "1a6c",
            // TreeEntry: tree_id = 1; tree_number = 2 is 0 and left out; changes = 3;
            // root_after = 4.
            "0a20",
            &"aa".repeat(32),
            "1a26",
            // Change: insert = 1. Insert: leaf_index = 1, rate_commitment = 2.
            "0a24",
            "0805",
            "1220",
            &"01".repeat(32),
            "2220",
            &"bb".repeat(32),
        ]
        .concat();
        assert_eq!(hex::encode(batch.encode_to_vec()), expected);
        assert_eq!(
            Batch::decode(hex::decode(expected).unwrap().as_slice()),
            Ok(batch)
        );
        // A removal is field 2 of the `oneof`, a tree number other than 0 is field 2 of the
        // entry, and a heartbeat is its two block ids alone.
        let removal = TreeEntry {
            tree_id: vec![0xAA; 32],
            tree_number: 3,
            changes: vec![Change::remove(7)],
            root_after: vec![0xBB; 32],
        };
        assert_eq!(
            hex::encode(removal.encode_to_vec()),
            [
                "0a20",
                &"aa".repeat(32),
                "1003",
                "1a04",
                "1202",
                "0807",
                "2220",
                &"bb".repeat(32)
            ]
            .concat()
        );
        let heartbeat = Batch {
            from_lez_block_id: 3,
            to_lez_block_id: 9,
            entries: vec![],
        };
        assert_eq!(hex::encode(heartbeat.encode_to_vec()), "08031009");
    }

    /// A batch of several trees round-trips, and its accessors find each tree's entry.
    #[test]
    fn test_a_batch_of_several_trees_round_trips() {
        let entry = |tree: u8, changes: Vec<Change>, root: u8| TreeEntry {
            tree_id: vec![tree; 32],
            tree_number: FIRST_TREE_NUMBER,
            changes,
            root_after: vec![root; 32],
        };
        let batch = Batch {
            from_lez_block_id: 10,
            to_lez_block_id: 20,
            entries: vec![
                entry(1, vec![Change::insert(0, leaf(1)), Change::remove(4)], 0xA1),
                entry(2, vec![Change::insert(9, leaf(2))], 0xA2),
            ],
        };
        let decoded = Batch::decode(batch.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, batch);
        assert_eq!(decoded.change_count(), 3);
        assert_eq!(decoded.entry(&[2; 32]).unwrap().root(), Some([0xA2; 32]));
        assert_eq!(decoded.entry(&[1; 32]).unwrap().tree(), Some([1; 32]));
        assert!(decoded.entry(&[3; 32]).is_none());
        // Fields of another length are no tree id and no root.
        let short = TreeEntry {
            tree_id: vec![1; 31],
            tree_number: FIRST_TREE_NUMBER,
            changes: vec![],
            root_after: vec![2; 33],
        };
        assert_eq!((short.tree(), short.root()), (None, None));
        assert_eq!(
            decoded.describe_changes(),
            "tree 01010101..: Insert leaf 0 (01000000..), Remove leaf 4; tree 02020202..: Insert \
             leaf 9 (02000000..)"
        );
        assert_eq!(
            decoded.describe_roots(),
            "tree 01010101.. at a1a1a1a1.., tree 02020202.. at a2a2a2a2.."
        );
        let heartbeat = Batch {
            from_lez_block_id: 21,
            to_lez_block_id: 22,
            entries: vec![],
        };
        assert_eq!(heartbeat.describe_changes(), "no changes");
        assert_eq!(heartbeat.describe_roots(), "no tree changed");
        assert_eq!(heartbeat.change_count(), 0);
    }

    /// The changes of several registries, as the blocks made them, become one group per tree
    /// in increasing `tree_id`, each tree's changes in the order they were made.
    #[test]
    fn test_changes_are_grouped_per_tree_in_tree_order() {
        let of = |tree: u8, change: Change| TreeChange {
            tree_id: [tree; 32],
            change,
        };
        let grouped = group_by_tree(vec![
            of(9, Change::insert(0, leaf(1))),
            of(2, Change::insert(0, leaf(2))),
            of(9, Change::remove(0)),
            of(2, Change::insert(1, leaf(3))),
            of(9, Change::insert(1, leaf(4))),
        ]);
        assert_eq!(
            grouped.keys().copied().collect::<Vec<_>>(),
            vec![[2; 32], [9; 32]]
        );
        assert_eq!(
            grouped[&[9; 32]],
            vec![
                Change::insert(0, leaf(1)),
                Change::remove(0),
                Change::insert(1, leaf(4))
            ]
        );
        assert_eq!(
            grouped[&[2; 32]],
            vec![Change::insert(0, leaf(2)), Change::insert(1, leaf(3))]
        );
        assert!(group_by_tree(vec![]).is_empty());
    }
}
