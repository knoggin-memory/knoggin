// SPDX-License-Identifier: AGPL-3.0-only
//! Chains: over random sequences of every operation with saves at random points, each a full
//! copy or a change file, opening the path of the newest save gives exactly the live store's
//! bytes. Some saves fail before their file is stored; some store a file whose answer is
//! lost, so the next save is built on the same file and the first stays as a side file; some
//! clear their mark only after more writes landed during the upload.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    dead_code,
    unreachable_pub
)]

mod support;

use knoggin_core::Store;
use knoggin_core::snapshot::{DirtyMark, SnapshotFile, SnapshotName, path};
use proptest::prelude::*;
use support::{Harness, op};

/// What happens after a step.
#[derive(Debug, Clone, Copy)]
enum Save {
    None,
    /// A good save, a full copy when `full` (or when the store needs one).
    Good {
        full: bool,
    },
    /// Encoded, but the upload failed: nothing is stored and nothing is cleared.
    Failed,
    /// Stored, but the answer was lost: the next save takes the next name on the same file.
    Lost,
    /// Stored; the mark is cleared only after the next step's writes.
    Late,
}

fn save() -> impl Strategy<Value = Save> {
    prop_oneof![
        6 => Just(Save::None),
        4 => any::<bool>().prop_map(|b| Save::Good { full: b }),
        1 => Just(Save::Failed),
        1 => Just(Save::Lost),
        1 => Just(Save::Late),
    ]
}

struct Saved {
    files: Vec<(SnapshotFile, Vec<u8>)>,
    /// The last stored file the store was told about: what the next change file is built on.
    tip: Option<SnapshotName>,
    next: u64,
    late: Option<DirtyMark>,
}

impl Saved {
    /// Encodes as a save would, stores the file unless the upload failed, and returns it with
    /// its mark.
    fn write(&mut self, store: &Store, full: bool, stored: bool) -> (SnapshotFile, DirtyMark) {
        let name = SnapshotName::new(1, self.next).unwrap();
        self.next += 1;
        let (file, content, mark) = match self.tip {
            Some(tip) if !full && !store.needs_base() => {
                let (content, mark) = store.encode_changes(tip);
                let file = SnapshotFile {
                    name,
                    prev: Some(tip),
                };
                (file, content, mark)
            }
            _ => {
                let (content, mark) = store.encode_full();
                (SnapshotFile { name, prev: None }, content, mark)
            }
        };
        if stored {
            self.files.push((file, content));
        }
        (file, mark)
    }

    /// Opens the path of `point` from the stored files.
    fn open(&self, point: SnapshotName) -> Store {
        let listing: Vec<SnapshotFile> = self.files.iter().map(|(f, _)| *f).collect();
        let path = path(&listing, point).expect("a complete path");
        let content = |f: &SnapshotFile| &self.files.iter().find(|(g, _)| g == f).unwrap().1;
        let (base, changes) = path.split_first().unwrap();
        Store::decode_chain(
            (base.name, 1, content(base)),
            changes.iter().map(|f| (*f, 1, content(f).clone())),
        )
        .unwrap()
    }
}

proptest! {
    // 256 cases, pinned so that PROPTEST_CASES cannot lower it.
    #![proptest_config(ProptestConfig { cases: 256, max_shrink_iters: 2_000, ..ProptestConfig::default() })]

    #[test]
    fn a_chain_opens_to_the_same_bytes(steps in prop::collection::vec((op(), 0_i64..=120_000, save()), 1..=200)) {
        let mut h = Harness::new();
        let mut saved = Saved { files: Vec::new(), tip: None, next: 1, late: None };
        for (step, (op, advance, action)) in steps.iter().enumerate() {
            h.now += advance;
            let _ = h.apply(op);
            if let Some(mark) = saved.late.take() {
                h.store.clear_dirty(mark);
            }
            let (file, mark) = match action {
                Save::None => continue,
                Save::Failed => {
                    saved.write(&h.store, false, false);
                    continue;
                }
                Save::Lost => {
                    saved.write(&h.store, false, true);
                    continue;
                }
                Save::Good { full } => saved.write(&h.store, *full, true),
                Save::Late => saved.write(&h.store, false, true),
            };
            let opened = saved.open(file.name);
            prop_assert!(opened.encode() == h.store.encode(), "step {} ({:?}, {:?}): bytes differ", step, op, action);
            let broken = opened.invariant_violations_for_test();
            prop_assert!(broken.is_empty(), "step {} ({:?}) broke invariants: {:?}", step, op, broken);
            saved.tip = Some(file.name);
            match action {
                Save::Late => saved.late = Some(mark),
                _ => h.store.clear_dirty(mark),
            }
        }
    }
}
