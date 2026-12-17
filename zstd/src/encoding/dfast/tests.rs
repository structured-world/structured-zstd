use super::*;
use crate::encoding::workspace::{IngestPlan, Workspace, no_trailing};

/// A matcher whose tables are laid out in `workspace`, in the given slot
/// format.
fn bound(workspace: &mut Workspace, tagged: bool) -> DfastMatchGenerator {
    let mut matcher = DfastMatchGenerator::new(1 << 20);
    matcher.set_hash_bits(12, 11);
    workspace.begin_layout(0, no_trailing, IngestPlan::Stream);
    workspace.open(matcher.tables_workspace_bytes(), usize::MAX);
    matcher.bind_tables(workspace, tagged);
    matcher
}

/// The tagged slot word for the +1-biased position `pos` under the 8-bit tag
/// `tag`, in this build's slot format.
fn tagged_word(pos: u32, tag: u32) -> u32 {
    live_slot_with_tag::<true>(pos, tag << (DFAST_TAG_TOP - DFAST_TAG_BITS))
}

/// Inserting a block of one repeated byte stores only its last long and last
/// short position and leaves both tables exactly as inserting every position
/// does: the others share those two keys and are overwritten in turn. After
/// mixed content, in both slot formats and at every short key width.
#[test]
fn a_repeated_byte_block_inserts_to_the_dense_tables() {
    let prefix: alloc::vec::Vec<u8> = (0..3000u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    for tagged in [false, true] {
        for mls in 4..=7u8 {
            for byte in [0u8, 0x41] {
                let mut ws_a = Workspace::new();
                let mut ws_b = Workspace::new();
                let build = |ws: &mut Workspace| {
                    // The key width lays the tables out anew, so it is set
                    // before they are bound.
                    let mut m = DfastMatchGenerator::new(1 << 20);
                    m.set_hash_bits(12, 11);
                    m.set_min_match(mls);
                    ws.begin_layout(0, no_trailing, IngestPlan::Stream);
                    ws.open(m.tables_workspace_bytes(), usize::MAX);
                    m.bind_tables(ws, tagged);
                    m.commit_input(&prefix);
                    m.insert_positions(m.history_abs_start, m.history_abs_start + prefix.len());
                    m.commit_input(alloc::vec![byte; 5000]);
                    m
                };
                let mut range = build(&mut ws_a);
                let mut each = build(&mut ws_b);
                let start = range.history_abs_start + prefix.len();
                let end = start + 5000;
                range.insert_positions(start, end);
                for pos in start..end {
                    each.insert_position(pos);
                }
                assert_eq!(
                    range.tables.as_mut_slice().to_vec(),
                    each.tables.as_mut_slice().to_vec(),
                    "tagged {tagged}, mls {mls}, byte {byte:#x}"
                );
            }
        }
    }
}

/// A tagged rebase moves every position by the reducer and keeps its tag;
/// a position at or under the reducer empties. The base moves by the
/// reducer in position units, not in slot units.
#[test]
fn a_tagged_rebase_moves_positions_and_keeps_tags() {
    let mut workspace = Workspace::new();
    let mut matcher = bound(&mut workspace, true);
    let base = matcher.position_base;
    let keep = tagged_word(DFAST_TAGGED_REBASE + 500, 0x5A);
    let drop = tagged_word(DFAST_TAGGED_REBASE, 0xFF);
    matcher.tables.as_mut_slice()[3] = keep;
    matcher.tables.as_mut_slice()[4] = drop;

    matcher.reduce(DFAST_TAGGED_REBASE);

    assert_eq!(matcher.tables[3], tagged_word(500, 0x5A));
    assert_eq!(matcher.tables[4], DFAST_EMPTY_SLOT);
    assert_eq!(
        matcher.position_base,
        base + DFAST_TAGGED_REBASE as usize,
        "the base moves in position units",
    );
}

/// A tagged table rebases before a position leaves its range, and keeps
/// the window across the rebase: a slot a window behind the new position
/// survives.
#[test]
fn a_tagged_table_rebases_within_its_range_and_keeps_the_window() {
    let mut workspace = Workspace::new();
    let mut matcher = bound(&mut workspace, true);
    let base = matcher.position_base;
    let near = base + DFAST_TAGGED_MAX_REL - DFAST_TAGGED_WINDOW_LIMIT;
    let slot = matcher.pack_slot(near);
    matcher.tables.as_mut_slice()[7] = tagged_word(slot, 1);

    let far = base + DFAST_TAGGED_MAX_REL + 1;
    matcher.ensure_room_for(far);

    assert!(far - matcher.position_base <= DFAST_TAGGED_MAX_REL);
    let kept = matcher.tables[7];
    assert_ne!(kept, DFAST_EMPTY_SLOT, "a slot within the window survives");
    assert_eq!(
        kept & DFAST_TAG_MASK,
        tagged_word(0, 1),
        "and keeps its tag"
    );
    assert_eq!(
        matcher.position_base + (dfast_tagged_pos(kept) as usize) - 1,
        near,
        "and still names the same position",
    );
}

/// A probe reads a tagged word only under its own tag; another tag in the
/// same slot reads as empty.
#[test]
fn a_tagged_slot_answers_only_its_own_tag() {
    let mut workspace = Workspace::new();
    let matcher = bound(&mut workspace, true);
    let shift = 64 - matcher.long_hash_bits;
    let mixed = 0x0123_4567_89AB_CDEFu64;
    let word = live_slot::<true>(42, mixed, shift);
    assert_eq!(matcher.packed_in(word, mixed, shift), 42);
    let other = mixed ^ (1u64 << (shift - DFAST_TAG_BITS as usize));
    assert_eq!(matcher.packed_in(word, other, shift), DFAST_EMPTY_SLOT);
}

/// Fresh tagged tables start at the floor the next frame begins at, not at the
/// previous frame's start: the layout runs after the history is retired and
/// before the reset applies the new floor, and a base left behind would make
/// the first insertion rebase once per `DFAST_TAGGED_REBASE` of the gap, each
/// a pass over both tables.
#[test]
fn fresh_tagged_tables_start_at_the_next_frames_floor() {
    let mut workspace = Workspace::new();
    let mut matcher = bound(&mut workspace, false);
    let floor = 3 * DFAST_TAGGED_REBASE as usize;
    matcher.retired = Some(RetiredHistory {
        next_floor: floor,
        kept: None,
    });
    workspace.begin_layout(0, no_trailing, IngestPlan::Stream);
    workspace.open(matcher.tables_workspace_bytes(), usize::MAX);
    matcher.bind_tables(&mut workspace, true);
    matcher.reset();
    assert_eq!(matcher.history_abs_start, floor);
    assert_eq!(matcher.position_base, floor);
}

/// Laying the tables out again in the other slot format is not a
/// continuation: they come back empty and fresh.
#[test]
fn changing_the_slot_format_empties_the_tables() {
    let mut workspace = Workspace::new();
    let mut matcher = bound(&mut workspace, true);
    matcher.tables.as_mut_slice()[0] = 0x1234;
    workspace.begin_layout(0, no_trailing, IngestPlan::Stream);
    workspace.open(matcher.tables_workspace_bytes(), usize::MAX);
    matcher.bind_tables(&mut workspace, false);
    assert!(!matcher.tagged);
    assert!(matcher.tables.iter().all(|&slot| slot == DFAST_EMPTY_SLOT));
}

/// Live tables filled from a dictionary's index are the tables hashing the
/// dictionary into them leaves, in either slot format: the same slots, the
/// last position of each key winning, counted from the same base.
#[test]
fn a_copied_dictionary_index_fills_the_tables_as_hashing_the_dictionary_does() {
    // Short repeating phrases, so many positions share a key and a slot keeps
    // only the last of them.
    let mut state = 0x2545_F491u32;
    let dict: alloc::vec::Vec<u8> = (0..3000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            b'a' + (state >> 30) as u8
        })
        .collect();
    for tagged in [false, true] {
        let mut hashed_workspace = Workspace::new();
        let mut hashed = bound(&mut hashed_workspace, tagged);
        hashed.commit_input(&dict);
        hashed.skip_matching_dense();

        let mut copied_workspace = Workspace::new();
        let mut copied = bound(&mut copied_workspace, tagged);
        copied.commit_input(&dict);
        copied.skip_matching_for_dict_copy();
        copied.finish_dict_copy();

        assert!(copied.dict_copied_from_index());
        assert_eq!(
            copied.position_base, hashed.position_base,
            "tagged {tagged}"
        );
        assert!(
            copied.tables.iter().any(|&slot| slot != DFAST_EMPTY_SLOT),
            "tagged {tagged}: the dictionary is indexed"
        );
        assert!(
            copied.tables.iter().eq(hashed.tables.iter()),
            "tagged {tagged}: the copied tables differ from the hashed ones"
        );
    }
}

/// A copy with no dictionary block committed indexes nothing and leaves the
/// live tables and their base as they were.
#[test]
fn a_dictionary_copy_without_a_block_leaves_the_tables_alone() {
    let mut workspace = Workspace::new();
    let mut matcher = bound(&mut workspace, false);
    matcher.tables.as_mut_slice()[5] = 0x77;
    let base = matcher.position_base;

    matcher.skip_matching_for_dict_copy();
    matcher.finish_dict_copy();

    assert!(matcher.dict.table().is_none());
    assert_eq!(matcher.tables[5], 0x77);
    assert_eq!(matcher.position_base, base);
}

/// Trimming a wrapped history puts the window back in one segment, its older
/// (ext) part in front of the prefix: a reader handed the window as one slice
/// then reads the window's bytes in input order, not the prefix alone.
#[test]
fn trimming_a_wrapped_window_puts_it_back_in_one_segment() {
    let mut workspace = Workspace::new();
    let mut matcher = bound(&mut workspace, false);
    let mut state = 0x2545_F491_u32;
    let mut input = alloc::vec::Vec::new();
    while matcher.ring.len == 0 {
        let block: alloc::vec::Vec<u8> = (0..32 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        input.extend_from_slice(&block);
        matcher.commit_input(&block);
        assert!(input.len() < 8 << 20, "the history never wrapped");
    }
    let window = matcher.window_size;

    matcher.trim_to_window();

    assert_eq!(matcher.ring.len, 0, "the ext segment is still apart");
    let start = matcher.history_start;
    assert_eq!(
        &matcher.history[start..start + window],
        &input[input.len() - window..],
        "the window is not in input order"
    );
}

/// The ring mode is the frame's, not the snapshot's: a frame that keeps its
/// history in one segment (long-distance matching reads the window as one
/// slice) still does after restoring a dictionary snapshot that a frame with
/// a wrapping history captured, and input past the window then drains instead
/// of wrapping.
#[test]
fn a_restored_snapshot_keeps_the_frames_ring_mode() {
    let mut snapshot_workspace = Workspace::new();
    let mut live_workspace = Workspace::new();
    let mut snapshot = bound(&mut snapshot_workspace, false);
    snapshot.set_ring(true);
    let mut live = bound(&mut live_workspace, false);
    live.set_ring(false);

    live.restore_snapshot(&mut snapshot);

    assert!(
        !live.ring.on,
        "the restore carried the snapshot's ring mode in"
    );
    let mut state = 0x9E37_79B9_u32;
    let block: alloc::vec::Vec<u8> = (0..32 * 1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    // Three windows of input: a ring would have wrapped twice.
    for _ in 0..96 {
        live.commit_input(&block);
        assert_eq!(live.ring.len, 0, "a one-segment history wrapped");
    }
}
