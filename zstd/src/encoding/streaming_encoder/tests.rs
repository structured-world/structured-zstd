use crate::decoding::StreamingDecoder;
use crate::encoding::{
    CompressionContext, CompressionLevel, EncoderDictionary, Matcher, Sequence, StreamingEncoder,
};

/// The read-size hint is the input that completes the block being filled,
/// a whole block when none is partly filled, under the block size the
/// context is set to.
#[test]
fn next_input_size_hint_completes_the_block() {
    let mut context = CompressionContext::new(CompressionLevel::Default);
    let mut frame = alloc::vec::Vec::new();
    let block = context.next_input_size_hint();
    assert_eq!(block, 128 * 1024);
    context.write(&mut frame, &[7u8; 100]).unwrap();
    assert_eq!(context.next_input_size_hint(), block - 100);
    context.flush(&mut frame).unwrap();
    assert_eq!(context.next_input_size_hint(), block);

    let mut capped = CompressionContext::new(CompressionLevel::Default);
    capped.set_target_block_size(Some(4096)).unwrap();
    capped.write(&mut frame, &[7u8; 1000]).unwrap();
    assert_eq!(capped.next_input_size_hint(), 4096 - 1000);
}

/// `compress_block` refuses a frame not begun, input still waiting for its
/// block, and a block past the frame's block size; an empty or incompressible
/// block appends nothing and reports it is to be stored as is.
#[test]
fn compress_block_refusals_and_raw_blocks() {
    let mut context = CompressionContext::new(CompressionLevel::Default);
    let mut payload = alloc::vec::Vec::new();
    assert!(context.compress_block(b"abc", &mut payload).is_err());
    let mut context = CompressionContext::new(CompressionLevel::Default);
    let mut frame = alloc::vec::Vec::new();
    context.write(&mut frame, b"waiting").unwrap();
    assert!(context.compress_block(b"abc", &mut payload).is_err());

    let mut context = CompressionContext::new(CompressionLevel::Default);
    assert_eq!(context.frame_block_size(), None);
    context.start_frame(&mut alloc::vec::Vec::new()).unwrap();
    let limit = context.frame_block_size().unwrap();
    assert!(
        context
            .compress_block(&alloc::vec![1u8; limit + 1], &mut payload)
            .is_err()
    );
    assert!(!context.compress_block(&[], &mut payload).unwrap());
    let mut state = 0x1234_5678u32;
    let noise: alloc::vec::Vec<u8> = (0..4096)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    assert!(!context.compress_block(&noise, &mut payload).unwrap());
    assert!(payload.is_empty());
}

/// The maximum block size caps every block of a streamed frame, and like the
/// other settings it is fixed once the frame has input.
#[test]
fn max_block_size_caps_streamed_blocks() {
    let input = b"streamed in small blocks ".repeat(400);
    let mut context = CompressionContext::new(CompressionLevel::Default);
    context.set_max_block_size(Some(1500)).unwrap();
    // Below the format's smallest maximum it is raised to it.
    let mut lower = CompressionContext::new(CompressionLevel::Default);
    lower.set_max_block_size(Some(10)).unwrap();
    lower.start_frame(&mut alloc::vec::Vec::new()).unwrap();
    assert_eq!(lower.frame_block_size(), Some(1024));

    let mut frame = alloc::vec::Vec::new();
    context.write(&mut frame, &input).unwrap();
    assert!(context.set_max_block_size(None).is_err());
    assert_eq!(context.frame_block_size(), Some(1500));
    context.finish_frame(&mut frame).unwrap();
    let mut decoder = StreamingDecoder::new(frame.as_slice());
    let mut out = alloc::vec::Vec::new();
    crate::io::Read::read_to_end(&mut decoder, &mut out).unwrap();
    assert_eq!(out, input);

    let mut out = alloc::vec::Vec::new();
    let mut encoder = StreamingEncoder::new(&mut out, CompressionLevel::Default);
    encoder.set_max_block_size(Some(2048)).unwrap();
    crate::io::Write::write_all(&mut encoder, &input).unwrap();
    encoder.finish().unwrap();
}

/// A hint is dropped by `clear_source_size_hint`, before a frame's input only.
#[test]
fn clear_source_size_hint_before_input() {
    let mut context = CompressionContext::new(CompressionLevel::Level(19));
    context.set_source_size_hint(1000).unwrap();
    context.clear_source_size_hint().unwrap();
    let mut frame = alloc::vec::Vec::new();
    context.write(&mut frame, b"x").unwrap();
    assert!(context.clear_source_size_hint().is_err());
    assert_eq!(context.buffered_input_len(), 1);
    context.finish_frame(&mut frame).unwrap();
    assert_eq!(context.buffered_input_len(), 0);
}

/// A failing producer on a streaming context: its blocks go out as literals
/// and the failure is reported once.
#[test]
fn compression_context_reports_producer_failure() {
    struct Fails;
    impl crate::encoding::sequences::SequenceProducer for Fails {
        fn produce(
            &mut self,
            _block: &[u8],
            _window_size: u64,
            _out: &mut alloc::vec::Vec<crate::encoding::sequences::ExternalSequence>,
        ) -> Result<(), crate::encoding::sequences::SequenceProducerError> {
            Err(crate::encoding::sequences::SequenceProducerError)
        }
    }
    let input = b"producer producer producer ".repeat(100);
    let mut context = CompressionContext::new(CompressionLevel::Default);
    context.set_sequence_producer(Some(alloc::boxed::Box::new(Fails)), false);
    let mut frame = alloc::vec::Vec::new();
    context.write(&mut frame, &input).unwrap();
    context.finish_frame(&mut frame).unwrap();
    assert!(context.take_sequence_producer_failure());
    assert!(!context.take_sequence_producer_failure());
    context.set_sequence_producer(None, false);
}

/// `compress_block` hands back ONE block's content even at the optimal
/// levels, whose frames split a block of text then noise into several
/// physical blocks: the caller writes one header for it.
#[test]
fn compress_block_returns_one_block_at_splitting_levels() {
    let mut block = Vec::new();
    let mut i = 0u32;
    while block.len() < 64 * 1024 {
        block.extend_from_slice(alloc::format!("record {i} status=shipped region=eu\n").as_bytes());
        i += 1;
    }
    block.truncate(64 * 1024);
    let mut state = 0x2545_F491u32;
    while block.len() < 128 * 1024 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        block.push(state as u8);
    }
    let mut context = CompressionContext::new(CompressionLevel::Level(19));
    context.start_frame(&mut alloc::vec::Vec::new()).unwrap();
    assert_eq!(context.frame_block_size(), Some(block.len()));
    let mut payload = alloc::vec::Vec::new();
    assert!(context.compress_block(&block, &mut payload).unwrap());

    let mut decoder = crate::decoding::FrameDecoder::new();
    decoder.begin_blocks(None).unwrap();
    // RFC 8878 3.1.1.2: Last_Block 0, Block_Type 2 (Compressed), Block_Size.
    let header = ((payload.len() as u32) << 3 | 2 << 1).to_le_bytes();
    let mut out = alloc::vec![0u8; block.len()];
    let n = decoder
        .decode_block([header[0], header[1], header[2]], &payload, &mut out)
        .unwrap();
    assert_eq!(&out[..n], &block[..]);
}

/// A context reused frame after frame writes exactly the frames a fresh
/// encoder writes for each, at every band of levels, with a dictionary and
/// without, pledged and not, small and past the dictionary attach cutoff:
/// what `finish_frame` keeps (the settings, the dictionary resident in the
/// match finder, its primed snapshot, the allocations, the entropy buffers)
/// must never carry one frame's state into the next. Two unsized dictionary
/// frames in a row are the case that once primed the resident dictionary into
/// the window a second time.
#[test]
fn a_reused_context_writes_the_frames_fresh_encoders_write() {
    fn write_all(context: &mut CompressionContext, frame: &mut Vec<u8>, mut data: &[u8]) {
        while !data.is_empty() {
            let taken = context.write(frame, data).expect("write");
            data = &data[taken..];
        }
    }

    let mut state = 0x9E37_79B9u32;
    let mut noise = |len: usize, alphabet: u32| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((state >> 24) % alphabet) as u8
            })
            .collect()
    };
    let text: Vec<u8> = (0..3_000u32)
        .flat_map(|i| alloc::format!("row {} key {} val {}\n", i % 97, i % 13, i % 7).into_bytes())
        .collect();
    let lines: Vec<u8> = (0..4_000u32)
        .flat_map(|i| alloc::format!("line {} of {}\n", i % 89, i % 7).into_bytes())
        .collect();
    // Pledged at even indices: a large pledged frame follows the unsized ones
    // so the copy-mode snapshot is captured and then restored.
    let payloads: Vec<Vec<u8>> = vec![
        text[..5_000].to_vec(),
        noise(20_000, 256),
        Vec::new(),
        text.clone(),
        noise(9_000, 16),
        text[1_000..1_700].to_vec(),
        text.clone(),
        text[2_000..2_600].to_vec(),
        text[..40_000].to_vec(),
        // Its first line recurs, so the frame's first position is a match
        // candidate the parse can take.
        lines[..3_000].to_vec(),
        lines.clone(),
    ];
    let dictionary = EncoderDictionary::from_serialized_or_raw_content(&text[..8_192])
        .expect("raw content is a dictionary");

    let mut diverged = Vec::new();
    for level in [-3, 1, 2, 3, 5, 6, 9, 12, 14, 16, 17, 19, 22] {
        for with_dictionary in [false, true] {
            let compression_level = CompressionLevel::from_level(level);
            let mut context = CompressionContext::new(compression_level);
            context.set_content_checksum(true).unwrap();
            if with_dictionary {
                context.set_encoder_dictionary(dictionary.clone()).unwrap();
            }
            for (index, payload) in payloads.iter().enumerate() {
                let pledged = index % 2 == 0;

                let mut fresh = StreamingEncoder::new(Vec::new(), compression_level);
                fresh.set_content_checksum(true).unwrap();
                if with_dictionary {
                    fresh.set_encoder_dictionary(dictionary.clone()).unwrap();
                }
                if pledged {
                    fresh
                        .set_pledged_content_size(payload.len() as u64)
                        .unwrap();
                }
                fresh.write_all(payload).unwrap();
                let expected = fresh.finish().unwrap();

                let mut frame = Vec::new();
                if pledged {
                    context
                        .set_pledged_content_size(payload.len() as u64)
                        .unwrap();
                }
                write_all(&mut context, &mut frame, payload);
                context.finish_frame(&mut frame).unwrap();
                if frame != expected {
                    diverged.push(alloc::format!(
                        "level {level}, dictionary {with_dictionary}, frame {index}: \
                         {} bytes reused against {} fresh",
                        frame.len(),
                        expected.len()
                    ));
                }
            }
        }
    }
    assert!(diverged.is_empty(), "{diverged:#?}");
}

/// A frame an encoder did not finish on a borrowed context (its pledge was not
/// met, so `finish` failed; it was dropped mid-frame; its pledge was never
/// written to) goes with that encoder. The next encoder's drain holds a whole
/// frame of its own, the one a fresh encoder writes, not the tail of the
/// frame before under that frame's pledge.
#[test]
fn a_frame_that_did_not_finish_is_not_continued_by_the_next_encoder() {
    let level = CompressionLevel::Default;
    let payload = b"the next frame, whole and on its own".repeat(64);
    let fresh = {
        let mut encoder = StreamingEncoder::new(Vec::new(), level);
        encoder.write_all(&payload).unwrap();
        encoder.finish().unwrap()
    };
    let mut context = CompressionContext::new(level);
    let next_frame = |context: &mut CompressionContext, case: &str| {
        let mut encoder = StreamingEncoder::with_context(Vec::new(), context);
        encoder.write_all(&payload).unwrap();
        let frame = encoder.finish().unwrap();
        assert!(frame == fresh, "{case}: the next frame is not a fresh one");
    };

    let mut encoder = StreamingEncoder::with_context(Vec::new(), &mut context);
    encoder.set_pledged_content_size(1000).unwrap();
    encoder.write_all(&[7u8; 600]).unwrap();
    assert!(encoder.finish().is_err());
    next_frame(&mut context, "short of the pledge");

    let mut encoder = StreamingEncoder::with_context(Vec::new(), &mut context);
    encoder.write_all(&[9u8; 300 * 1024]).unwrap();
    drop(encoder);
    next_frame(&mut context, "dropped mid-frame");

    let mut encoder = StreamingEncoder::with_context(Vec::new(), &mut context);
    encoder.set_pledged_content_size(5).unwrap();
    assert!(encoder.finish().is_err());
    next_frame(&mut context, "pledged and never written");
}

/// The encoder's frame settings reach the context it writes through: a
/// block-size target, the content-size flag and the dictionary-ID flag each
/// give the frame the context gives with the same setting, and a frame other
/// than the one without it. The context reports the dictionary it holds.
#[test]
fn encoder_settings_reach_its_context() {
    let dict_raw = include_bytes!("../../../dict_tests/dictionary");
    let payload: Vec<u8> = (0..400u32)
        .flat_map(|i| alloc::format!("tenant=demo table=orders key={i} region=eu\n").into_bytes())
        .collect();
    type Setting = fn(&mut CompressionContext) -> Result<(), crate::io::Error>;
    type EncoderSetting = fn(&mut StreamingEncoder<Vec<u8>>) -> Result<(), crate::io::Error>;
    let settings: [(&str, Setting, EncoderSetting); 3] = [
        (
            "target block size",
            |context| context.set_target_block_size(Some(2048)),
            |encoder| encoder.set_target_block_size(Some(2048)),
        ),
        (
            "content size flag",
            |context| context.set_content_size_flag(false),
            |encoder| encoder.set_content_size_flag(false),
        ),
        (
            "dictionary ID flag",
            |context| context.set_dictionary_id_flag(false),
            |encoder| encoder.set_dictionary_id_flag(false),
        ),
    ];
    let through_context = |setting: Setting| {
        let mut context = CompressionContext::new(CompressionLevel::Default);
        context.set_dictionary_from_bytes(dict_raw).unwrap();
        assert!(context.dictionary().is_some());
        setting(&mut context).unwrap();
        let mut frame = Vec::new();
        context
            .set_pledged_content_size(payload.len() as u64)
            .unwrap();
        context.write(&mut frame, &payload).unwrap();
        context.finish_frame(&mut frame).unwrap();
        frame
    };
    for (name, setting, encoder_setting) in settings {
        let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Default);
        encoder.set_dictionary_from_bytes(dict_raw).unwrap();
        encoder_setting(&mut encoder).unwrap();
        encoder
            .set_pledged_content_size(payload.len() as u64)
            .unwrap();
        encoder.write_all(&payload).unwrap();
        let frame = encoder.finish().unwrap();
        assert!(
            frame == through_context(setting),
            "{name}: not the context's frame"
        );
        assert!(
            frame != through_context(|_| Ok(())),
            "{name}: the setting changed nothing"
        );
    }
}

/// Unsized frames in a row keep one table geometry, so a reused context keeps
/// the previous frame's table entries and only moves the floor past them,
/// where the pledged frames above change geometry and start from cleared
/// tables. At the btultra2 levels, which parse a frame's first block twice,
/// the reused frames still have to be the ones a fresh encoder writes.
#[test]
fn consecutive_unsized_frames_reuse_a_btultra2_context_like_fresh_ones() {
    let lines: Vec<u8> = (0..4_000u32)
        .flat_map(|i| alloc::format!("line {} of {}\n", i % 89, i % 7).into_bytes())
        .collect();
    // Few symbols, so short matches abound and nearly every hash bucket holds
    // an entry, which is what lets a stale one be read before it is replaced.
    let mut state = 0x2545_F491u32;
    let mut noise = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                b'a' + ((state >> 24) % 16) as u8
            })
            .collect()
    };
    let payloads = [noise(50_000), noise(60_000), lines, noise(30_000)];
    let mut diverged = Vec::new();
    for level in [19, 20, 22] {
        let level = CompressionLevel::from_level(level);
        let mut context = CompressionContext::new(level);
        for (index, payload) in payloads.iter().enumerate() {
            let mut fresh = StreamingEncoder::new(Vec::new(), level);
            fresh.write_all(payload).unwrap();
            let expected = fresh.finish().unwrap();

            let mut frame = Vec::new();
            let mut rest = payload.as_slice();
            while !rest.is_empty() {
                let taken = context.write(&mut frame, rest).unwrap();
                rest = &rest[taken..];
            }
            context.finish_frame(&mut frame).unwrap();
            if frame != expected {
                diverged.push(alloc::format!(
                    "{level:?}, frame {index}: {} bytes reused against {} fresh",
                    frame.len(),
                    expected.len()
                ));
            }
        }
    }
    assert!(diverged.is_empty(), "{diverged:#?}");
}

/// The match finder keeps what it built from a dictionary across frames: the
/// primed snapshot a large frame restores, and the dictionary left resident
/// for the next small one. Replacing or removing the dictionary on a reused
/// context has to drop both, or the next frame searches the old dictionary's
/// tables while its header names the new one.
#[test]
fn a_replaced_dictionary_leaves_nothing_of_the_old_one_behind() {
    let text: Vec<u8> = (0..3_000u32)
        .flat_map(|i| alloc::format!("row {} key {} val {}\n", i % 97, i % 13, i % 7).into_bytes())
        .collect();
    let other: Vec<u8> = text.iter().rev().copied().collect();
    let first = EncoderDictionary::from_serialized_or_raw_content(&text[..8_192]).unwrap();
    let second = EncoderDictionary::from_serialized_or_raw_content(&other[..8_192]).unwrap();
    // Past every attach cutoff, then small: one frame captures the snapshot,
    // the next leaves the dictionary resident.
    let payloads = [&text[..], &text[..900]];

    let mut diverged = Vec::new();
    for level in [1, 3, 5, 12, 16, 19] {
        let level = CompressionLevel::from_level(level);
        let mut context = CompressionContext::new(level);
        context.set_encoder_dictionary(first.clone()).unwrap();
        for payload in payloads {
            context
                .set_pledged_content_size(payload.len() as u64)
                .unwrap();
            context.write(&mut Vec::new(), payload).unwrap();
            context.finish_frame(&mut Vec::new()).unwrap();
        }
        for replacement in [Some(&second), None] {
            match replacement {
                Some(dictionary) => context.set_encoder_dictionary(dictionary.clone()).unwrap(),
                None => context.set_dictionary_from_bytes(&[]).unwrap(),
            }
            for (index, payload) in payloads.into_iter().enumerate() {
                let mut fresh = StreamingEncoder::new(Vec::new(), level);
                if let Some(dictionary) = replacement {
                    fresh.set_encoder_dictionary(dictionary.clone()).unwrap();
                }
                fresh
                    .set_pledged_content_size(payload.len() as u64)
                    .unwrap();
                fresh.write_all(payload).unwrap();
                let expected = fresh.finish().unwrap();

                let mut frame = Vec::new();
                context
                    .set_pledged_content_size(payload.len() as u64)
                    .unwrap();
                context.write(&mut frame, payload).unwrap();
                context.finish_frame(&mut frame).unwrap();
                if frame != expected {
                    diverged.push(alloc::format!(
                        "{level:?}, dictionary {}, frame {index}: {} bytes reused against {} fresh",
                        replacement.is_some(),
                        frame.len(),
                        expected.len()
                    ));
                }
            }
        }
    }
    assert!(diverged.is_empty(), "{diverged:#?}");
}

/// A level set on a reused context replaces the level and every override
/// the previous frames ran under, so the frame is the one a fresh encoder at
/// that level writes, whichever level and parameters came before.
#[test]
fn a_new_level_on_a_reused_context_drops_the_old_tuning() {
    use crate::encoding::{CompressionParameters, Strategy};

    let text: Vec<u8> = (0..3_000u32)
        .flat_map(|i| alloc::format!("row {} key {} val {}\n", i % 97, i % 13, i % 7).into_bytes())
        .collect();
    let tuned = CompressionParameters::builder(CompressionLevel::from_level(3))
        .strategy(Strategy::Btopt)
        .window_log(17)
        .build()
        .unwrap();
    let mut context = CompressionContext::new(CompressionLevel::from_level(3));
    let mut diverged = Vec::new();
    for level in [19, 1, 12, -2, 5, 22, 3] {
        context.set_parameters(&tuned).unwrap();
        context.write(&mut Vec::new(), &text).unwrap();
        context.finish_frame(&mut Vec::new()).unwrap();

        let level = CompressionLevel::from_level(level);
        context.set_compression_level(level).unwrap();
        let mut frame = Vec::new();
        context.write(&mut frame, &text).unwrap();
        context.finish_frame(&mut frame).unwrap();

        let mut fresh = StreamingEncoder::new(Vec::new(), level);
        fresh.write_all(&text).unwrap();
        let expected = fresh.finish().unwrap();
        if frame != expected {
            diverged.push(alloc::format!(
                "{level:?}: {} bytes reused against {} fresh",
                frame.len(),
                expected.len()
            ));
        }
    }
    assert!(diverged.is_empty(), "{diverged:#?}");
}

#[test]
fn the_reported_footprint_covers_what_compressing_retained() {
    // `heap_size` backs `ZSTD_sizeof_CCtx`, so a caller budgets against it.
    // Everything the encoder keeps between blocks and frames has to appear
    // there: the match-finder's tables, the retained Huffman table and its
    // parked spare, and the Huffman weight builder's buffers, which live on
    // the compressor state precisely so they are not reallocated per block.
    // A term omitted from the sum is invisible to every roundtrip test, so
    // pin it here: compressing must move the number, and the number must
    // then cover the buffers that are demonstrably still held.
    let mut enc = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(3));
    let before = enc.heap_size();

    // Unpredictable enough that the matcher leaves plenty of literals, but
    // drawn from a narrow alphabet so those literals are worth Huffman-coding:
    // over the full 256 they would be emitted raw and the weight builder would
    // never run at all, leaving nothing retained to check. Long enough to span
    // several blocks.
    let payload: Vec<u8> = (0..300_000u32)
        .map(|i| ((i.wrapping_mul(2654435761) >> 24) % 32) as u8)
        .collect();
    enc.write_all(&payload).expect("write");
    enc.flush().expect("flush");

    let after = enc.heap_size();
    assert!(
        after > before,
        "compressing retained buffers the footprint does not report: {before} -> {after}",
    );
    // The match-finder alone accounts for most of that growth, so the check
    // above would pass with the weight scratch missing from the sum entirely.
    // Prove it is a term: take it out and the reported total must fall by
    // exactly its own size.
    let scratch = core::mem::take(&mut enc.context.state.huff_weights);
    let scratch_heap = scratch.heap_size();
    assert!(
        scratch_heap > 0,
        "the weight builder's buffers should be populated after compressing",
    );
    let without_scratch = enc.heap_size();
    assert_eq!(
        after - without_scratch,
        scratch_heap,
        "the weight scratch is retained across blocks but is not counted in \
         the reported footprint",
    );
    enc.context.state.huff_weights = scratch;
    assert_eq!(enc.heap_size(), after, "restoring must undo the removal");

    // The entropy state kept between blocks is the other half of the figure:
    // the FSE tables each axis holds in its two slots. It survives the frame,
    // so a caller sizing a context has to be told about it. Checked by removal
    // rather than by comparison: the match-finder's share alone exceeds it, so
    // any "total is at least the parts" assertion would pass with the term
    // missing entirely.
    let entropy = enc.context.state.fse_tables.heap_size();
    assert!(
        entropy > 0,
        "compressing should have left entropy state retained",
    );
    let with_entropy = enc.heap_size();
    let saved_tables = core::mem::replace(
        &mut enc.context.state.fse_tables,
        crate::encoding::frame_compressor::FseTables::new(),
    );
    assert_eq!(
        with_entropy - enc.heap_size(),
        entropy,
        "the entropy state is retained but not counted in the reported footprint",
    );
    enc.context.state.fse_tables = saved_tables;
    assert_eq!(enc.heap_size(), with_entropy, "restoring must undo removal");
}
use crate::io::{Error, ErrorKind, Read, Write};
use alloc::vec;
use alloc::vec::Vec;

struct TinyMatcher {
    input: crate::encoding::block_input::BlockInput,
    window_size: u64,
}

impl TinyMatcher {
    fn new(window_size: u64) -> Self {
        Self {
            input: Default::default(),
            window_size,
        }
    }
}

impl Matcher for TinyMatcher {
    fn get_last_space(&mut self) -> &[u8] {
        self.input.last_block()
    }

    fn fill_in_place(
        &mut self,
        capacity: usize,
        fill: &mut dyn FnMut(&mut crate::encoding::HistoryBuf) -> (usize, bool),
    ) -> (usize, bool) {
        self.input.fill(capacity, fill)
    }

    fn uncommitted_input(&self) -> &[u8] {
        self.input.uncommitted()
    }

    fn commit_filled(&mut self, len: usize) {
        self.input.commit(len);
    }

    fn skip_matching(&mut self) {}

    fn start_matching(&mut self, mut handle_sequence: impl FnMut(Sequence)) {
        handle_sequence(Sequence::Literals {
            len: self.input.last_block().len(),
        });
    }

    fn reset(&mut self, _level: CompressionLevel) {
        self.input.clear();
    }

    fn window_size(&self) -> u64 {
        self.window_size
    }
}

struct FailingWriteOnce {
    writes: usize,
    fail_on_write_number: usize,
    sink: Vec<u8>,
}

impl FailingWriteOnce {
    fn new(fail_on_write_number: usize) -> Self {
        Self {
            writes: 0,
            fail_on_write_number,
            sink: Vec::new(),
        }
    }
}

impl Write for FailingWriteOnce {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Error> {
        self.writes += 1;
        if self.writes == self.fail_on_write_number {
            return Err(super::other_error("injected write failure"));
        }
        self.sink.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

struct FailingWithKind {
    writes: usize,
    fail_on_write_number: usize,
    kind: ErrorKind,
}

impl FailingWithKind {
    fn new(fail_on_write_number: usize, kind: ErrorKind) -> Self {
        Self {
            writes: 0,
            fail_on_write_number,
            kind,
        }
    }
}

impl Write for FailingWithKind {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Error> {
        self.writes += 1;
        if self.writes == self.fail_on_write_number {
            return Err(Error::from(self.kind));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

struct PartialThenFailWriter {
    writes: usize,
    fail_on_write_number: usize,
    partial_prefix_len: usize,
    terminal_failure: bool,
    sink: Vec<u8>,
}

impl PartialThenFailWriter {
    fn new(fail_on_write_number: usize, partial_prefix_len: usize) -> Self {
        Self {
            writes: 0,
            fail_on_write_number,
            partial_prefix_len,
            terminal_failure: false,
            sink: Vec::new(),
        }
    }
}

impl Write for PartialThenFailWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Error> {
        if self.terminal_failure {
            return Err(super::other_error("injected terminal write failure"));
        }

        self.writes += 1;
        if self.writes == self.fail_on_write_number {
            let written = core::cmp::min(self.partial_prefix_len, buf.len());
            if written > 0 {
                self.sink.extend_from_slice(&buf[..written]);
                self.terminal_failure = true;
                return Ok(written);
            }
            return Err(super::other_error("injected terminal write failure"));
        }

        self.sink.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// Regression: the streaming encoder cuts full 128 KiB blocks with the same
/// pre-splitter (`ZSTD_compress_frameChunk` via `ZSTD_splitBlock`) as the
/// frame compressor's reader path, so both entry points emit the same frame
/// for the same pledged input. Without it the streaming frame (the CLI path)
/// was 5.8 % larger at L6 on this corpus file.
#[test]
fn streaming_encoder_pre_splits_full_blocks_like_the_frame_compressor() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/decodecorpus_files/z000033");
    let data = std::fs::read(path).unwrap();
    for level in [6, 16] {
        let mut streamed = Vec::new();
        let mut enc = StreamingEncoder::new(&mut streamed, CompressionLevel::Level(level));
        enc.set_pledged_content_size(data.len() as u64).unwrap();
        for chunk in data.chunks(8192) {
            enc.write_all(chunk).unwrap();
        }
        enc.finish().unwrap();
        let mut read = Vec::new();
        let mut fc: crate::encoding::FrameCompressor<&[u8], &mut Vec<u8>> =
            crate::encoding::FrameCompressor::new(CompressionLevel::Level(level));
        fc.set_source_size_hint(data.len() as u64);
        fc.set_source(&data[..]);
        fc.set_drain(&mut read);
        fc.compress();
        // The block stream after the frame header must be identical (the
        // headers may describe the window differently).
        let (_, streamed_header) =
            crate::decoding::frame::read_frame_header(&streamed[..]).unwrap();
        let (_, read_header) = crate::decoding::frame::read_frame_header(&read[..]).unwrap();
        assert_eq!(
            streamed[usize::from(streamed_header)..],
            read[usize::from(read_header)..],
            "level {level}: streaming blocks must be pre-split like the reader path"
        );
    }
}

/// Regression: the matcher and the frame gates resolve from the SAME size
/// (`pledged_content_size.or(source_size_hint)`), whatever order the setters
/// ran in. A 4 KiB pledge followed by a 1 MiB advisory hint left the matcher
/// on the 1 MiB backend while the gates synchronized to the 4 KiB strategy.
#[test]
fn streaming_encoder_matcher_and_gates_resolve_from_one_size() {
    let mut enc = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(13));
    enc.set_pledged_content_size(4096).unwrap();
    enc.set_source_size_hint(1 << 20).unwrap();
    enc.write_all(&[0u8; 4096]).unwrap();
    assert_eq!(
        enc.context.state.matcher.active_backend(),
        enc.context.state.strategy_tag.backend(),
        "matcher backend must match the synchronized strategy ({:?})",
        enc.context.state.strategy_tag,
    );
    enc.finish().unwrap();
}

/// A pledged stream under a window wider than its level's lays its history out
/// for the whole pledge, so reading it never moves the history out of the
/// context's workspace into an allocation of its own.
#[test]
fn a_pledged_stream_past_the_level_window_keeps_its_history_in_the_workspace() {
    let level = CompressionLevel::Level(3);
    let params = crate::encoding::CompressionParameters::builder(level)
        .window_log(23)
        .build()
        .unwrap();
    let input: Vec<u8> = (0..4u32 << 20)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8 & 0x3F)
        .collect();
    let mut enc = StreamingEncoder::new(Vec::new(), level);
    enc.set_parameters(&params).unwrap();
    enc.set_pledged_content_size(input.len() as u64).unwrap();
    enc.write_all(&input).unwrap();
    assert_eq!(
        enc.context.state.matcher.owned_table_and_history_bytes().1,
        0,
        "the history outgrew the room laid out for the pledge"
    );
    let compressed = enc.finish().unwrap();
    let mut decoded = Vec::with_capacity(input.len());
    crate::decoding::FrameDecoder::new()
        .decode_all_to_vec(&compressed, &mut decoded)
        .unwrap();
    assert_eq!(decoded, input);
}

/// A stream of unknown size that slides its window keeps its history in the
/// room the context laid out, on every backend that slides by blocks: the
/// double-fast ring, the double-fast history kept in one segment under
/// long-distance matching, and the row and tree histories. Laid out smaller
/// than what the first eviction reserves, the history moved to an allocation
/// of its own on every frame, beside the workspace room it left unused.
#[test]
fn a_sliding_stream_keeps_its_history_in_the_workspace() {
    let input: Vec<u8> = (0..1u32 << 20)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8 & 0x3F)
        .collect();
    let cases = [(3, false), (9, false), (16, false)]
        .into_iter()
        .chain(cfg!(feature = "ldm").then_some((3, true)));
    for (level, long_distance) in cases {
        let level = CompressionLevel::Level(level);
        let params = crate::encoding::CompressionParameters::builder(level)
            .window_log(18)
            .enable_long_distance_matching(long_distance)
            .build()
            .unwrap();
        let mut enc = StreamingEncoder::new(Vec::new(), level);
        enc.set_parameters(&params).unwrap();
        enc.write_all(&input).unwrap();
        assert_eq!(
            enc.context.state.matcher.owned_table_and_history_bytes().1,
            0,
            "{level:?}, long distance {long_distance}: the history left the workspace"
        );
        let compressed = enc.finish().unwrap();
        let mut decoded = Vec::with_capacity(input.len());
        crate::decoding::FrameDecoder::new()
            .decode_all_to_vec(&compressed, &mut decoded)
            .unwrap();
        assert_eq!(decoded, input);
    }
}

/// Regression: a streamed periodic input at the btlazy2 levels round-trips.
/// The pre-splitter cuts short mid-stream blocks out of full 128 KiB
/// buffers; the binary-tree lazy backend must accept those short committed
/// blocks (this crashed with an out-of-bounds access in the AVX2 row
/// monolith on x86).
#[test]
fn streaming_periodic_btlazy2_roundtrips() {
    const LINES: &[&[u8]] = &[
        b"ts=2026-03-26T21:39:28Z level=INFO msg=\"flush memtable\" tenant=demo table=orders region=eu-west\n",
        b"ts=2026-03-26T21:39:29Z level=INFO msg=\"rotate segment\" tenant=demo table=orders region=eu-west\n",
        b"ts=2026-03-26T21:39:30Z level=INFO msg=\"compact level\" tenant=demo table=orders region=eu-west\n",
        b"ts=2026-03-26T21:39:31Z level=INFO msg=\"write block\" tenant=demo table=orders region=eu-west\n",
    ];
    // Past the L15 window (2^22): the crash needed candidates farther than
    // the current best's offset magnitude, which only exist once the input
    // exceeds the window.
    let target = 6 * 1024 * 1024usize;
    let mut data = Vec::with_capacity(target);
    'fill: loop {
        for line in LINES {
            if data.len() + line.len() > target {
                break 'fill;
            }
            data.extend_from_slice(line);
        }
    }
    for level in [13, 15] {
        let mut out = Vec::new();
        let mut enc = StreamingEncoder::new(&mut out, CompressionLevel::Level(level));
        for chunk in data.chunks(64 * 1024) {
            enc.write_all(chunk).unwrap();
        }
        enc.finish().unwrap();
        let mut decoder = crate::decoding::FrameDecoder::new();
        let mut round = Vec::with_capacity(data.len());
        decoder
            .decode_all_to_vec(&out, &mut round)
            .unwrap_or_else(|e| panic!("L{level} decode failed: {e:?}"));
        assert_eq!(round, data, "L{level} streamed periodic roundtrip");
    }
}

/// The streaming raw-literals gate follows the effective parameters like the
/// frame compressor's: a positive `target_length` override on a fast level
/// disables literal compression on a plain frame and on a dictionary frame,
/// whose dictionary is prepared with the override.
#[test]
fn streaming_encoder_literal_gate_follows_the_effective_target_length() {
    use crate::encoding::CompressionParameters;
    let params = CompressionParameters::builder(CompressionLevel::Level(1))
        .target_length(8)
        .build()
        .expect("valid override");
    let mut plain = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(1));
    plain.set_parameters(&params).unwrap();
    plain.write_all(b"plain frame payload").unwrap();
    assert!(plain.context.state.literal_compression_disabled);
    let dict: Vec<u8> = (0..4096u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let mut with_dict = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(1));
    with_dict.set_parameters(&params).unwrap();
    with_dict
        .set_encoder_dictionary(crate::encoding::EncoderDictionary::from_dictionary(
            crate::decoding::Dictionary::from_raw_content(0xD1C7_0018, dict).unwrap(),
        ))
        .unwrap();
    with_dict.write_all(b"dictionary frame payload").unwrap();
    assert!(with_dict.context.state.literal_compression_disabled);

    // A strategy knob alone moves a level-22 dictionary frame onto the fast
    // strategy with its CDict row's targetLength (999), the fast step, which
    // the gate reads as well.
    let fast = CompressionParameters::builder(CompressionLevel::Level(22))
        .strategy(crate::encoding::Strategy::Fast)
        .build()
        .expect("valid override");
    let dict: Vec<u8> = (0..4096u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let mut moved = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(22));
    moved.set_parameters(&fast).unwrap();
    moved
        .set_encoder_dictionary(crate::encoding::EncoderDictionary::from_dictionary(
            crate::decoding::Dictionary::from_raw_content(0xD1C7_001D, dict).unwrap(),
        ))
        .unwrap();
    moved.write_all(b"dictionary frame payload").unwrap();
    assert!(moved.context.state.literal_compression_disabled);
}

/// Pre-write `set_magicless(true)` → emitted frame omits the
/// magic prefix AND round-trips through a magicless-aware
/// decoder.
#[test]
fn streaming_encoder_set_magicless_before_write_omits_magic_and_roundtrips() {
    use crate::common::MAGIC_NUM;
    let payload = b"streaming-magicless-roundtrip-".repeat(64);

    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder
        .set_magicless(true)
        .expect("set_magicless pre-write");
    encoder.write_all(&payload).unwrap();
    let compressed = encoder.finish().unwrap();

    assert!(
        !compressed.starts_with(&MAGIC_NUM.to_le_bytes()),
        "magicless frame must omit the 4-byte magic prefix",
    );

    let mut decoder = crate::decoding::FrameDecoder::new();
    decoder.set_magicless(true);
    let mut cursor: &[u8] = compressed.as_slice();
    decoder.init(&mut cursor).expect("magicless init");
    decoder
        .decode_blocks(&mut cursor, crate::decoding::BlockDecodingStrategy::All)
        .expect("decode_blocks");
    let mut decoded: Vec<u8> = Vec::new();
    decoder
        .collect_to_writer(&mut decoded)
        .expect("collect_to_writer");
    assert_eq!(decoded, payload);
}

/// `set_magicless` after the first write MUST return an error
/// (the frame header has already been emitted, flipping the flag
/// can't affect the current frame). Mirrors
/// `set_pledged_content_size` / `set_source_size_hint` semantics.
#[test]
fn streaming_encoder_set_magicless_after_first_write_errors() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.write_all(b"first-block").unwrap();
    let err = encoder
        .set_magicless(true)
        .expect_err("set_magicless after first write must error");
    assert_eq!(
        err.kind(),
        crate::io::ErrorKind::InvalidInput,
        "expected InvalidInput when setting magicless after frame_started, got {err:?}",
    );
}

#[test]
fn streaming_encoder_roundtrip_multiple_writes() {
    let payload = b"streaming-encoder-roundtrip-".repeat(1024);
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    for chunk in payload.chunks(313) {
        encoder.write_all(chunk).unwrap();
    }
    let compressed = encoder.finish().unwrap();

    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn flush_emits_nonempty_partial_output() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.write_all(b"partial-block").unwrap();
    encoder.flush().unwrap();
    let flushed_len = encoder.get_ref().len();
    assert!(
        flushed_len > 0,
        "flush should emit header+partial block bytes"
    );
    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, b"partial-block");
}

#[test]
fn flush_without_writes_does_not_emit_frame_header() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.flush().unwrap();
    assert!(encoder.get_ref().is_empty());
}

#[test]
fn block_boundary_write_emits_block_in_same_call() {
    let mut boundary = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(4),
        Vec::new(),
        CompressionLevel::Uncompressed,
    );
    let mut below = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(4),
        Vec::new(),
        CompressionLevel::Uncompressed,
    );

    boundary.write_all(b"ABCD").unwrap();
    below.write_all(b"ABC").unwrap();

    let boundary_len = boundary.get_ref().len();
    let below_len = below.get_ref().len();
    assert!(
        boundary_len > below_len,
        "full block should be emitted immediately at block boundary"
    );
}

#[test]
fn finish_consumes_encoder_and_emits_frame() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.write_all(b"abc").unwrap();
    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, b"abc");
}

#[test]
fn finish_without_writes_emits_empty_frame() {
    let encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert!(decoded.is_empty());
}

#[test]
fn write_empty_buffer_returns_zero() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    assert_eq!(encoder.write(&[]).unwrap(), 0);
    let _ = encoder.finish().unwrap();
}

#[test]
fn uncompressed_level_roundtrip() {
    let payload = b"uncompressed-streaming-roundtrip".repeat(64);
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Uncompressed);
    for chunk in payload.chunks(41) {
        encoder.write_all(chunk).unwrap();
    }
    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn better_level_streaming_roundtrip() {
    let payload = b"better-level-streaming-test".repeat(256);
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Better);
    for chunk in payload.chunks(53) {
        encoder.write_all(chunk).unwrap();
    }
    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn zero_window_matcher_returns_invalid_input_error() {
    let mut encoder = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(0),
        Vec::new(),
        CompressionLevel::Fastest,
    );
    let err = encoder.write_all(b"payload").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

#[test]
fn best_level_streaming_roundtrip() {
    // 200 KiB payload crosses the 128 KiB block boundary, exercising
    // multi-block emission and matcher state carry-over for Best.
    let payload = b"best-level-streaming-test".repeat(8 * 1024);
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Best);
    for chunk in payload.chunks(53) {
        encoder.write_all(chunk).unwrap();
    }
    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn write_failure_poisoning_is_sticky() {
    let mut encoder = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(4),
        FailingWriteOnce::new(1),
        CompressionLevel::Uncompressed,
    );

    assert!(encoder.write_all(b"ABCD").is_err());
    assert!(encoder.flush().is_err());
    assert!(encoder.write_all(b"EFGH").is_err());
    assert_eq!(encoder.get_ref().sink.len(), 0);
    assert!(encoder.finish().is_err());
}

#[test]
fn poisoned_encoder_returns_original_error_kind() {
    let mut encoder = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(4),
        FailingWithKind::new(1, ErrorKind::BrokenPipe),
        CompressionLevel::Uncompressed,
    );

    let first_error = encoder.write_all(b"ABCD").unwrap_err();
    assert_eq!(first_error.kind(), ErrorKind::BrokenPipe);

    let second_error = encoder.write_all(b"EFGH").unwrap_err();
    assert_eq!(second_error.kind(), ErrorKind::BrokenPipe);
}

#[test]
fn write_reports_progress_but_poisoning_is_sticky_after_later_block_failure() {
    let payload = b"ABCDEFGHIJKL";
    let mut encoder = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(4),
        FailingWriteOnce::new(3),
        CompressionLevel::Uncompressed,
    );

    let first_write = encoder.write(payload).unwrap();
    assert_eq!(first_write, 8);
    assert!(encoder.write(&payload[first_write..]).is_err());
    assert!(encoder.flush().is_err());
    assert!(encoder.write_all(b"EFGH").is_err());
}

#[test]
fn partial_write_failure_after_progress_poisons_encoder() {
    let payload = b"ABCDEFGHIJKL";
    let mut encoder = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(4),
        PartialThenFailWriter::new(3, 1),
        CompressionLevel::Uncompressed,
    );

    let first_write = encoder.write(payload).unwrap();
    assert_eq!(first_write, 8);

    let second_write = encoder.write(&payload[first_write..]);
    assert!(second_write.is_err());
    assert!(encoder.flush().is_err());
    assert!(encoder.write_all(b"MNOP").is_err());
}

#[test]
fn new_with_matcher_and_get_mut_work() {
    let matcher = TinyMatcher::new(128 * 1024);
    let mut encoder =
        StreamingEncoder::new_with_matcher(matcher, Vec::new(), CompressionLevel::Fastest);
    encoder.get_mut().extend_from_slice(b"");
    encoder.write_all(b"custom-matcher").unwrap();
    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, b"custom-matcher");
}

#[test]
fn pledged_content_size_written_in_header() {
    let payload = b"hello world, pledged size test";
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder
        .set_pledged_content_size(payload.len() as u64)
        .unwrap();
    encoder.write_all(payload).unwrap();
    let compressed = encoder.finish().unwrap();

    // Verify FCS is present and correct
    let header = crate::decoding::frame::read_frame_header(compressed.as_slice())
        .unwrap()
        .0;
    assert_eq!(header.frame_content_size(), payload.len() as u64);

    // Verify roundtrip
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn pledged_content_size_mismatch_returns_error() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.set_pledged_content_size(100).unwrap();
    encoder.write_all(b"short payload").unwrap(); // 13 bytes != 100 pledged
    let err = encoder.finish().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

#[test]
fn write_exceeding_pledge_returns_error() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.set_pledged_content_size(5).unwrap();
    let err = encoder.write_all(b"exceeds five bytes").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

#[test]
fn write_straddling_pledge_reports_partial_progress() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.set_pledged_content_size(5).unwrap();
    // write() should accept exactly 5 bytes (partial progress)
    assert_eq!(encoder.write(b"abcdef").unwrap(), 5);
    // Next write should fail — pledge exhausted
    let err = encoder.write(b"g").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

#[test]
fn encoded_scratch_capacity_is_reused_across_blocks() {
    let payload = vec![0xAB; 64 * 3];
    let mut encoder = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(64),
        Vec::new(),
        CompressionLevel::Uncompressed,
    );

    encoder.write_all(&payload[..64]).unwrap();
    let first_capacity = encoder.context.encoded_scratch.capacity();
    assert!(
        first_capacity >= 67,
        "expected encoded scratch to keep block header + payload capacity",
    );

    encoder.write_all(&payload[64..128]).unwrap();
    let second_capacity = encoder.context.encoded_scratch.capacity();
    assert!(
        second_capacity >= first_capacity,
        "encoded scratch capacity should be reused across block emits",
    );

    encoder.write_all(&payload[128..]).unwrap();
    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn pledged_content_size_after_write_returns_error() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.write_all(b"already writing").unwrap();
    let err = encoder.set_pledged_content_size(15).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
}

#[test]
fn source_size_hint_directly_reduces_window_header() {
    let payload = b"streaming-source-size-hint".repeat(64);

    let mut no_hint = StreamingEncoder::new(Vec::new(), CompressionLevel::from_level(11));
    no_hint.write_all(payload.as_slice()).unwrap();
    let no_hint_frame = no_hint.finish().unwrap();
    let no_hint_header = crate::decoding::frame::read_frame_header(no_hint_frame.as_slice())
        .unwrap()
        .0;
    let no_hint_window = no_hint_header.window_size().unwrap();

    let mut with_hint = StreamingEncoder::new(Vec::new(), CompressionLevel::from_level(11));
    with_hint
        .set_source_size_hint(payload.len() as u64)
        .unwrap();
    with_hint.write_all(payload.as_slice()).unwrap();
    let late_hint_err = with_hint
        .set_source_size_hint(payload.len() as u64)
        .unwrap_err();
    assert_eq!(late_hint_err.kind(), ErrorKind::InvalidInput);
    let with_hint_frame = with_hint.finish().unwrap();
    let with_hint_header = crate::decoding::frame::read_frame_header(with_hint_frame.as_slice())
        .unwrap()
        .0;
    let with_hint_window = with_hint_header.window_size().unwrap();

    assert!(
        with_hint_window <= no_hint_window,
        "source size hint should not increase advertised window"
    );

    let mut decoder = StreamingDecoder::new(with_hint_frame.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// A frame whose pledged size the window covers is single-segment at any size
/// and with a dictionary, as upstream writes it (`ZSTD_writeFrameHeader`):
/// the decoder then reserves the content, not the next power of two above it.
#[test]
fn a_pledged_frame_the_window_covers_is_single_segment() {
    let text: Vec<u8> = (0..60_000u32)
        .flat_map(|i| alloc::format!("row {} key {} val {}\n", i % 97, i % 13, i % 7).into_bytes())
        .collect();
    let dictionary = EncoderDictionary::from_serialized_or_raw_content(&text[..8_192])
        .expect("raw content is a dictionary");
    for size in [100usize, 600, 16 * 1024 + 1, 64 * 1024, 1 << 20] {
        let payload = &text[..size];
        for with_dictionary in [false, true] {
            let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::from_level(3));
            if with_dictionary {
                encoder.set_encoder_dictionary(dictionary.clone()).unwrap();
            }
            encoder.set_pledged_content_size(size as u64).unwrap();
            encoder.write_all(payload).unwrap();
            let frame = encoder.finish().unwrap();
            let header = crate::decoding::frame::read_frame_header(frame.as_slice())
                .unwrap()
                .0;
            assert!(
                header.descriptor.single_segment_flag(),
                "{size} bytes, dictionary {with_dictionary}: windowed frame"
            );
            assert_eq!(header.frame_content_size(), size as u64);
        }
    }
}

#[test]
fn single_segment_requires_pledged_to_fit_matcher_window() {
    let payload = b"streaming-window-gate-".repeat(60); // 1320 bytes
    let mut encoder = StreamingEncoder::new_with_matcher(
        TinyMatcher::new(1024),
        Vec::new(),
        CompressionLevel::Fastest,
    );
    encoder
        .set_pledged_content_size(payload.len() as u64)
        .unwrap();
    encoder.write_all(payload.as_slice()).unwrap();
    let compressed = encoder.finish().unwrap();

    let header = crate::decoding::frame::read_frame_header(compressed.as_slice())
        .unwrap()
        .0;
    assert_eq!(header.frame_content_size(), payload.len() as u64);
    assert!(
        !header.descriptor.single_segment_flag(),
        "single-segment must stay off when pledged content size exceeds matcher window"
    );
    assert!(
        header.window_size().unwrap() >= 1024,
        "window descriptor should be present when single-segment is disabled"
    );
}

#[test]
fn ensure_frame_started_refreshes_stale_strategy_tag_at_reset() {
    // The literal-compression gates (`min_literals_to_compress`,
    // `min_gain`) read `state.strategy_tag`. Regression: every
    // reset site MUST refresh that tag from the active compression
    // level — relying on construction-time initialization alone is
    // not enough, because later mutations or reuse patterns can
    // leave the tag stale.
    //
    // To exercise the RESET-time refresh (not just the
    // construction-time init that `StreamingEncoder::new` does for
    // free), this test deliberately corrupts `state.strategy_tag`
    // to a value that does NOT match the active level, then
    // triggers `ensure_frame_started` and asserts the reset path
    // wrote the correct tag back. If the sync line in
    // `ensure_frame_started` were deleted, the corrupted value
    // would survive the write and fail the assertion.
    use crate::encoding::strategy::StrategyTag;
    for level in [
        CompressionLevel::Fastest,
        CompressionLevel::Default,
        CompressionLevel::Better,
        CompressionLevel::Best,
    ] {
        let expected = StrategyTag::for_compression_level(level);
        let mut encoder = StreamingEncoder::new(Vec::new(), level);
        // Pick a sentinel that differs from the legitimate tag so
        // a missing reset-time sync is observable. BtUltra2 is the
        // most-aggressive variant; the four levels above resolve
        // to Fast/Dfast/Lazy/Lazy respectively, none equal to it.
        let sentinel = StrategyTag::BtUltra2;
        assert_ne!(
            expected, sentinel,
            "sentinel must differ from the legitimate tag at level {level:?}",
        );
        encoder.context.state.strategy_tag = sentinel;
        encoder.write_all(b"x").unwrap();
        assert_eq!(
            encoder.context.state.strategy_tag, expected,
            "reset-time strategy_tag sync missing at level {level:?}: \
                 sentinel survived `ensure_frame_started`",
        );
        let _ = encoder.finish().unwrap();
    }
}

/// Level 22 advertises the largest default window (`window_log 27` =
/// 128 MiB). Because streaming omits FCS, that window is written verbatim
/// into the frame header — so the encoder's max window MUST NOT exceed the
/// decoder's [`crate::common::MAXIMUM_ALLOWED_WINDOW_SIZE`], or our own
/// decoder rejects our own frame with `WindowSizeTooBig`. Regression for
/// the encoder↔decoder window-cap mismatch: streaming L22 must round-trip
/// through `StreamingDecoder` (and, implicitly, any stock zstd decoder,
/// which accepts up to the same 128 MiB default).
#[test]
fn level_22_streaming_window_roundtrips_in_our_decoder() {
    let payload = b"level-22-streaming-window-cap-".repeat(512);
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::from_level(22));
    for chunk in payload.chunks(101) {
        encoder.write_all(chunk).unwrap();
    }
    let compressed = encoder.finish().unwrap();

    // The advertised window equals the L22 default (128 MiB) and must sit
    // at or below the decoder cap — otherwise the round-trip below fails.
    let header = crate::decoding::frame::read_frame_header(compressed.as_slice())
        .unwrap()
        .0;
    let window = header.window_size().unwrap();
    assert!(
        window <= crate::common::MAXIMUM_ALLOWED_WINDOW_SIZE,
        "L22 advertised window {window} exceeds decoder cap {}",
        crate::common::MAXIMUM_ALLOWED_WINDOW_SIZE,
    );

    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// `set_content_checksum(false)` before the first write must clear the
/// frame header's `Content_Checksum_flag` and the frame must still
/// round-trip through the decoder.
#[test]
fn streaming_encoder_set_content_checksum_false_clears_header_flag() {
    let payload = b"streaming-checksum-toggle-".repeat(64);
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder
        .set_content_checksum(false)
        .expect("set_content_checksum pre-write");
    encoder.write_all(&payload).unwrap();
    let compressed = encoder.finish().unwrap();

    let header = crate::decoding::frame::read_frame_header(compressed.as_slice())
        .unwrap()
        .0;
    assert!(
        !header.descriptor.content_checksum_flag(),
        "content_checksum(false) must clear the frame header flag",
    );

    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// With the `hash` feature, disabling the checksum must drop exactly the
/// 4-byte XXH64 trailer: the same payload encoded with the checksum on is
/// 4 bytes longer and its header flag is set.
#[cfg(feature = "hash")]
#[test]
fn streaming_encoder_set_content_checksum_false_omits_trailer() {
    let payload = b"streaming-checksum-trailer-".repeat(64);

    let mut with = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    // Explicit: the encoder default is off (upstream library parity).
    with.set_content_checksum(true)
        .expect("set_content_checksum pre-write");
    with.write_all(&payload).unwrap();
    let with_checksum = with.finish().unwrap();

    let mut without = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    without
        .set_content_checksum(false)
        .expect("set_content_checksum pre-write");
    without.write_all(&payload).unwrap();
    let without_checksum = without.finish().unwrap();

    assert!(
        crate::decoding::frame::read_frame_header(with_checksum.as_slice())
            .unwrap()
            .0
            .descriptor
            .content_checksum_flag(),
        "default checksum-on frame must set the header flag",
    );
    assert_eq!(
        with_checksum.len(),
        without_checksum.len() + 4,
        "checksum-on frame must carry exactly the 4-byte XXH64 trailer",
    );
}

/// `set_content_checksum` after the first write must error: the frame
/// header (and its checksum flag) is already emitted, so a late flip would
/// desync the header flag from the emitted trailer. Mirrors
/// `set_magicless` / `set_pledged_content_size` semantics.
#[test]
fn streaming_encoder_set_content_checksum_after_first_write_errors() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.write_all(b"first-block").unwrap();
    let err = encoder
        .set_content_checksum(false)
        .expect_err("set_content_checksum after first write must error");
    assert_eq!(
        err.kind(),
        ErrorKind::InvalidInput,
        "expected InvalidInput when setting content checksum after frame_started, got {err:?}",
    );
}

#[test]
fn no_pledged_size_omits_fcs_from_header() {
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Fastest);
    encoder.write_all(b"no pledged size").unwrap();
    let compressed = encoder.finish().unwrap();

    // FCS should be omitted from the header; the decoder reports absent FCS as 0.
    let header = crate::decoding::frame::read_frame_header(compressed.as_slice())
        .unwrap()
        .0;
    assert_eq!(header.frame_content_size(), 0);
    // Verify the descriptor confirms FCS field is truly absent (0 bytes),
    // not just FCS present with value 0.
    assert_eq!(header.descriptor.frame_content_size_bytes().unwrap(), 0);
}

#[test]
fn streaming_encoder_with_dictionary_roundtrips_and_carries_dict_id() {
    use alloc::format;
    let dict_raw = include_bytes!("../../../dict_tests/dictionary");
    let dict_id = crate::decoding::Dictionary::decode_dict(dict_raw)
        .unwrap()
        .id;

    // Dictionary-resembling payload (the dict was trained on similar lines),
    // fed in many small writes so the dict + cross-block matching are both
    // exercised by the streaming path.
    let mut payload = Vec::new();
    for i in 0..400u32 {
        payload.extend_from_slice(
            format!("tenant=demo table=orders key={i} region=eu payload=aaaaabbbbbccccc\n")
                .as_bytes(),
        );
    }

    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(19));
    encoder
        .set_dictionary_from_bytes(dict_raw)
        .expect("attach dictionary");
    for chunk in payload.chunks(777) {
        encoder.write_all(chunk).unwrap();
    }
    let compressed = encoder.finish().unwrap();

    // The frame header advertises the dictionary ID (single-segment is
    // disabled for dictionary frames, so an explicit window is present).
    let header = crate::decoding::frame::read_frame_header(compressed.as_slice())
        .unwrap()
        .0;
    assert_eq!(header.dictionary_id(), Some(dict_id));

    // Round-trip through a decoder primed with the SAME dictionary.
    let mut decoder =
        StreamingDecoder::new_with_dictionary_bytes(compressed.as_slice(), dict_raw).unwrap();
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);

    // The dictionary is actually used: the dict frame is no larger than the
    // no-dictionary frame on this dict-resembling payload (a dict that was
    // ignored could only ever make the frame the same size or bigger).
    let mut nodict = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(19));
    for chunk in payload.chunks(777) {
        nodict.write_all(chunk).unwrap();
    }
    let nodict_frame = nodict.finish().unwrap();
    assert!(
        compressed.len() <= nodict_frame.len(),
        "dict frame {} should not exceed no-dict frame {}",
        compressed.len(),
        nodict_frame.len()
    );
}

#[test]
fn streaming_encoder_strategy_override_survives_frame_start() {
    // A `.strategy(...)` override must drive BOTH the matcher and the
    // literal-compression gates (`state.strategy_tag`) once the frame
    // starts. `ensure_frame_started` re-syncs the tag, so without persisting
    // the override it would silently fall back to the level's strategy and
    // diverge from `FrameCompressor` for the same parameters.
    use crate::encoding::{CompressionParameters, Strategy};
    let level = CompressionLevel::Fastest;
    let level_tag = crate::encoding::strategy::StrategyTag::for_compression_level(level);
    let override_tag = Strategy::Greedy.tag();
    assert_ne!(
        level_tag, override_tag,
        "test needs an override that changes the derived tag"
    );

    let params = CompressionParameters::builder(level)
        .strategy(Strategy::Greedy)
        .build()
        .unwrap();
    let payload = b"override must outlive the frame header";
    let mut encoder = StreamingEncoder::new(Vec::new(), level);
    encoder.set_parameters(&params).unwrap();
    encoder.write_all(payload).unwrap();
    assert_eq!(
        encoder.context.state.strategy_tag, override_tag,
        "strategy override was discarded when the frame started"
    );

    let compressed = encoder.finish().unwrap();
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn streaming_encoder_uncompressed_with_dictionary_omits_dict_id() {
    // At `Uncompressed` the matcher cannot prime a dictionary, so an
    // attached dictionary must NOT be reflected in the frame: advertising a
    // `Dictionary_ID` would force a dictionary at decode time for a frame
    // that does not actually depend on one. Mirrors `FrameCompressor`'s
    // `use_dictionary_state` gate.
    let dict_raw = include_bytes!("../../../dict_tests/dictionary");
    let payload = b"tenant=demo table=orders region=eu payload=aaaaabbbbbccccc";
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Uncompressed);
    encoder
        .set_dictionary_from_bytes(dict_raw)
        .expect("attach dictionary");
    encoder.write_all(payload).unwrap();
    let compressed = encoder.finish().unwrap();

    let header = crate::decoding::frame::read_frame_header(compressed.as_slice())
        .unwrap()
        .0;
    assert_eq!(
        header.dictionary_id(),
        None,
        "uncompressed frame must not require a dictionary at decode time"
    );

    // Decodes WITHOUT any dictionary.
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// A raw-content dictionary has no ID, and RFC 8878 spells that as an absent
/// field rather than a stored zero. Writing the zero would advertise dictionary
/// 0 to every decoder that resolves by ID, while the bytes the frame actually
/// needs are only available to a caller who was told about them separately.
#[test]
fn raw_dictionary_leaves_the_id_out_of_the_streaming_header() {
    use crate::decoding::Dictionary;
    use crate::encoding::EncoderDictionary;

    let content: Vec<u8> = b"tenant=demo region=eu table=orders payload="
        .iter()
        .copied()
        .cycle()
        .take(2048)
        .collect();
    let mut payload = Vec::new();
    while payload.len() < 8192 {
        payload.extend_from_slice(&content);
    }

    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Default);
    encoder
        .set_encoder_dictionary(EncoderDictionary::from_dictionary(
            Dictionary::from_raw_content(0, content.clone()).expect("a raw dictionary has no id"),
        ))
        .expect("a raw dictionary must attach");
    encoder.write_all(&payload).unwrap();
    let compressed = encoder.finish().unwrap();

    // Read the descriptor byte itself: a parsed header reports a stored zero as
    // "no dictionary" either way, so only the Dictionary_ID_flag (bits 0-1 of
    // the byte after the 4-byte magic) shows whether the field was written.
    assert_eq!(
        compressed[4] & 0b11,
        0,
        "a dictionary with no id must leave the Dictionary_ID field out, \
         not store a zero in it"
    );

    // The frame still needs those bytes, so it decodes only when they are given.
    let mut decoder = StreamingDecoder::new_with_dictionary_handle(
        compressed.as_slice(),
        &crate::decoding::DictionaryHandle::from_dictionary(
            Dictionary::from_raw_content(0, content).expect("a raw dictionary has no id"),
        ),
    )
    .unwrap();
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// The same entry point takes an empty buffer as "no dictionary" and clears,
/// rather than reporting one too small to use.
#[test]
fn set_dictionary_from_bytes_with_an_empty_buffer_clears_the_dictionary() {
    let content: Vec<u8> = b"tenant=demo region=eu table=orders payload="
        .iter()
        .copied()
        .cycle()
        .take(2048)
        .collect();
    let mut payload = Vec::new();
    while payload.len() < 8192 {
        payload.extend_from_slice(&content);
    }

    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Default);
    encoder
        .set_dictionary_from_bytes(&content)
        .expect("the dictionary attaches");
    encoder
        .set_dictionary_from_bytes(&[])
        .expect("an empty buffer is how a caller says there is no dictionary");
    encoder.write_all(&payload).unwrap();
    let compressed = encoder.finish().unwrap();

    // Decodes with no dictionary supplied, which it could not do had the
    // earlier attach survived.
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// Clearing is an attach like any other, and both of the attach's refusals
/// hold for it: a frame already open has its dictionary decided, and a stream
/// that failed a write answers with the failure it kept rather than pretending
/// the change took.
#[test]
fn clearing_the_stream_dictionary_is_refused_where_attaching_is() {
    let content: Vec<u8> = b"tenant=demo region=eu table=orders payload="
        .iter()
        .copied()
        .cycle()
        .take(1024)
        .collect();

    // Once the frame is open.
    let mut enc = StreamingEncoder::new(Vec::new(), CompressionLevel::Default);
    enc.set_dictionary_from_bytes(&content).expect("attach");
    enc.write_all(b"the frame starts here").unwrap();
    let err = enc
        .set_dictionary_from_bytes(&[])
        .expect_err("the frame's dictionary is already decided");
    assert!(
        alloc::format!("{err:?}").contains("before the first write"),
        "unexpected error: {err:?}",
    );

    // On a stream whose write failed, the kept failure comes back instead.
    let mut enc = StreamingEncoder::new(FailingWriteOnce::new(1), CompressionLevel::Fastest);
    let big = vec![b'x'; 512 * 1024];
    let _ = enc.write_all(&big);
    let _ = enc.flush();
    assert!(
        enc.set_dictionary_from_bytes(&[]).is_err(),
        "a poisoned stream answers with its failure, not with success",
    );
}

/// Clearing has to give back what the attach took. The dictionary's entropy
/// tables are built at attach time and reported by `heap_size`; dropping only
/// the dictionary would leave the encoder holding Huffman and FSE allocations
/// it can no longer reach, for as long as it lives.
#[test]
fn clearing_the_stream_dictionary_gives_back_what_it_allocated() {
    // A SERIALIZED dictionary, not raw content: the entropy tables are what
    // the attach allocates, and raw content has none — with it the cache is
    // empty and this test could not tell a leak from a clean clear.
    let content = include_bytes!("../../../dict_tests/dictionary").to_vec();

    let mut enc = StreamingEncoder::new(Vec::new(), CompressionLevel::Default);
    let empty = enc.heap_size();
    enc.set_dictionary_from_bytes(&content)
        .expect("the dictionary attaches");
    let attached = enc.heap_size();
    assert!(
        attached > empty,
        "attaching should have allocated something to give back: {empty} -> {attached}",
    );

    enc.set_dictionary_from_bytes(&[]).expect("clear");
    assert_eq!(
        enc.heap_size(),
        empty,
        "a cleared dictionary must leave the encoder holding no more than it did before",
    );
}

/// A frame borrows the dictionary's entropy tables by address, so replacing
/// or removing the dictionary between frames must leave no slot of the
/// context reading them.
#[test]
fn a_replaced_or_removed_stream_dictionary_leaves_no_table_lent() {
    use crate::encoding::frame_compressor::{LastHuffTable, PreviousFseTable};
    let content = include_bytes!("../../../dict_tests/dictionary").to_vec();
    let payload = include_bytes!("../../../dict_tests/files/auditd.service");
    let lends = |context: &CompressionContext| {
        let tables = &context.state.fse_tables;
        matches!(context.state.last_huff_table, LastHuffTable::Dictionary(_))
            || [
                &tables.ll_previous,
                &tables.ml_previous,
                &tables.of_previous,
            ]
            .into_iter()
            .any(|slot| matches!(slot, Some(PreviousFseTable::Dictionary(..))))
    };
    let mut context = CompressionContext::new(CompressionLevel::Level(1));
    for replace in [true, false] {
        context.set_dictionary_from_bytes(&content).unwrap();
        context.write(&mut Vec::new(), payload).unwrap();
        context.finish_frame(&mut Vec::new()).unwrap();
        assert!(
            lends(&context),
            "precondition: the frame borrowed the tables"
        );
        if replace {
            let other = EncoderDictionary::from_serialized_or_raw_content(&payload[..512]).unwrap();
            context.set_encoder_dictionary(other).unwrap();
        } else {
            context.set_dictionary_from_bytes(&[]).unwrap();
        }
        assert!(
            !lends(&context),
            "a table of the dictionary that went is still lent (replace: {replace})"
        );
    }
}

/// The streaming setter is the same upstream entry point as the one-shot one
/// (`ZSTD_CCtx_loadDictionary` on a streaming context), which loads in
/// `ZSTD_dct_auto` mode: bytes without `ZSTD_MAGIC_DICTIONARY` are raw content.
#[test]
fn set_dictionary_from_bytes_takes_unmagicked_bytes_as_raw_content() {
    use crate::decoding::Dictionary;

    let content: Vec<u8> = b"tenant=demo region=eu table=orders payload="
        .iter()
        .copied()
        .cycle()
        .take(2048)
        .collect();
    assert_ne!(
        content[..4],
        crate::decoding::DICTIONARY_MAGIC,
        "the fixture must not start with the dictionary magic",
    );
    let mut payload = Vec::new();
    while payload.len() < 8192 {
        payload.extend_from_slice(&content);
    }

    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Default);
    encoder
        .set_dictionary_from_bytes(&content)
        .expect("raw content must load the way `zstd -D` loads it");
    encoder.write_all(&payload).unwrap();
    let compressed = encoder.finish().unwrap();

    // No header field to advertise: a raw-content dictionary carries no id.
    assert_eq!(compressed[4] & 0b11, 0);

    let mut decoder = StreamingDecoder::new_with_dictionary_handle(
        compressed.as_slice(),
        &crate::decoding::DictionaryHandle::from_dictionary(
            Dictionary::from_raw_content(0, content).expect("a raw dictionary has no id"),
        ),
    )
    .unwrap();
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// A small block the negative levels search without asking the classifier is
/// still recorded on the repeat grid. A later block that carries a copy of it
/// among unique noise reads as noise to the classifier, and only the grid can
/// send it to the search that finds the copy; left unrecorded, the block went
/// out raw with the match sitting in the matcher's history.
#[test]
fn a_block_searched_without_the_classifier_is_found_again() {
    let noise = |mut state: u32, len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    };
    let small = noise(0x1234_5678, 10 * 1024);
    let mut large = small.clone();
    large.extend(noise(0x9E37_79B9, 118 * 1024));

    for level in [-7, -1] {
        let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(level));
        encoder.write_all(&small).unwrap();
        encoder.flush().unwrap();
        encoder.write_all(&large).unwrap();
        let compressed = encoder.finish().unwrap();

        let total = small.len() + large.len();
        assert!(
            compressed.len() < total - 8 * 1024,
            "level {level}: {} bytes from {total}, the copy of the first block was not found",
            compressed.len(),
        );
        let mut decoder = StreamingDecoder::new(compressed.as_slice());
        let mut decoded = Vec::new();
        decoder.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded.len(), total);
        assert_eq!(&decoded[..small.len()], &small[..]);
        assert_eq!(&decoded[small.len()..], &large[..]);
    }
}

/// A streamed uncompressed frame hashes each block as it goes out, so its
/// content checksum verifies on decode.
#[cfg(feature = "hash")]
#[test]
fn a_streamed_raw_frame_carries_a_valid_checksum() {
    let payload: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 253) as u8).collect();
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Uncompressed);
    encoder.set_content_checksum(true).unwrap();
    encoder.write_all(&payload).unwrap();
    let compressed = encoder.finish().unwrap();
    // Content_Checksum_flag (RFC 8878 3.1.1.1.1.5).
    assert_ne!(compressed[4] & 0b100, 0);
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// The buffer the last write fills is cut where its content changes, once the
/// frame has saved enough for the pre-splitter to run: the prefix goes out
/// when the buffer fills and the suffix waits to close the frame. Uncut, the
/// whole buffer would go out with the write and the frame would close on an
/// empty last block.
#[test]
fn a_buffer_filled_by_the_last_write_is_pre_split_where_its_content_changes() {
    let mut payload = b"log line with a steady shape, ".repeat(320 * 1024 / 30 + 1);
    payload.truncate(320 * 1024);
    let mut state = 0x2545_F491_u32;
    payload.extend((0..64 * 1024).map(|_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as u8
    }));
    let mut encoder = StreamingEncoder::new(Vec::new(), CompressionLevel::Level(19));
    encoder.write_all(&payload).unwrap();
    let compressed = encoder.finish().unwrap();
    // RFC 8878 3.1.1.2: a 3-byte header (Last_Block, Block_Type, Block_Size)
    // then the content: Block_Size bytes, or one byte for an RLE block.
    let (_, header_len) = crate::decoding::frame::read_frame_header(&compressed[..]).unwrap();
    let mut at = usize::from(header_len);
    let last = loop {
        let header =
            u32::from_le_bytes([compressed[at], compressed[at + 1], compressed[at + 2], 0]);
        let (block_type, size) = ((header >> 1) & 3, (header >> 3) as usize);
        at += 3 + if block_type == 1 { 1 } else { size };
        if header & 1 == 1 {
            break (block_type, size);
        }
    };
    assert_ne!(
        last,
        (0, 0),
        "the full buffer went out uncut: the frame closed on an empty block"
    );
    let mut decoder = StreamingDecoder::new(compressed.as_slice());
    let mut decoded = Vec::new();
    decoder.read_to_end(&mut decoded).unwrap();
    assert_eq!(decoded, payload);
}

/// Regenerated size of every block of a frame made only of raw and RLE blocks
/// (RFC 8878 3.1.1.2: Block_Size is the regenerated size for both).
fn raw_and_rle_block_sizes(frame: &[u8]) -> Vec<usize> {
    let (_, header_len) = crate::decoding::frame::read_frame_header(frame).unwrap();
    let mut at = usize::from(header_len);
    let mut sizes = Vec::new();
    loop {
        let header = u32::from_le_bytes([frame[at], frame[at + 1], frame[at + 2], 0]);
        let (block_type, size) = ((header >> 1) & 3, (header >> 3) as usize);
        assert!(
            block_type < 2,
            "a compressed block in a frame of zeros and noise"
        );
        at += 3 + if block_type == 1 { 1 } else { size };
        sizes.push(size);
        if header & 1 == 1 {
            return sizes;
        }
    }
}

/// What the frame saved stops licensing the pre-splitter once a span of
/// input as long as upstream's default job has gone by
/// (`frame_compressor::savings_span`): there each job starts its own
/// `consumedSrcSize - producedCSize` from zero. Counted over the whole frame
/// instead, the savings of a run of zeros kept the splitter cutting the noise
/// after it into its smallest pieces to the end of the frame. Through the
/// streaming encoder, the reader path and the one-shot slice alike.
#[test]
fn savings_stop_licensing_cuts_after_a_job_span_of_noise() {
    let block = crate::common::MAX_BLOCK_SIZE as usize;
    let level = CompressionLevel::Level(3);
    let mut payload = vec![0u8; 8 * block];
    let mut state = 0x2545_F491_u32;
    payload.extend((0..96 * block).map(|_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as u8
    }));
    let mut encoder = StreamingEncoder::new(Vec::new(), level);
    for chunk in payload.chunks(10_000) {
        encoder.write_all(chunk).unwrap();
    }
    let streamed = encoder.finish().unwrap();
    // Upstream `ZSTDMT_computeTargetJobLog` without long-distance matching:
    // `2^max(20, windowLog + 2)`, held to 2^30.
    let span = (encoder_window_size(&streamed) as usize * 4).clamp(1 << 20, 1 << 30);
    assert!(
        span + 4 * block < payload.len(),
        "the payload outlasts one span"
    );
    let mut read = Vec::new();
    let mut fc: crate::encoding::FrameCompressor<&[u8], &mut Vec<u8>> =
        crate::encoding::FrameCompressor::new(level);
    fc.set_source(&payload[..]);
    fc.set_drain(&mut read);
    fc.compress();
    let one_shot = crate::encoding::compress_to_vec(&payload[..], level);
    for (path, frame) in [
        ("streaming", &streamed),
        ("reader", &read),
        ("one-shot", &one_shot),
    ] {
        let mut start = 0usize;
        for size in raw_and_rle_block_sizes(frame) {
            // The first block of the next span is the first the splitter
            // sees without savings; every one after it is whole.
            if start >= span + block {
                assert!(
                    size == block || start + size == payload.len(),
                    "{path}: noise cut at {start} ({size} bytes) a span past the zeros"
                );
            }
            start += size;
        }
        assert_eq!(start, payload.len(), "{path}: blocks cover the input");
    }
}

/// A block a flush emits once a savings span has gone by is the new span's
/// first: what it saves counts there, and the next full block's pre-split does
/// not reset it. Counted to the old span instead, the reset at that next block
/// dropped it.
#[test]
fn a_flushed_block_opens_the_next_savings_span() {
    let block = crate::common::MAX_BLOCK_SIZE as usize;
    let mut context = CompressionContext::new(CompressionLevel::Level(3));
    let mut out = Vec::new();
    let zeros = vec![0u8; block];
    let mut span = usize::MAX;
    while (context.emitted as usize) < span {
        let mut rest = &zeros[..];
        while !rest.is_empty() {
            let n = context.write(&mut out, rest).unwrap();
            rest = &rest[n..];
        }
        span = crate::encoding::frame_compressor::savings_span(context.state.matcher.window_size())
            as usize;
    }
    let old_span_savings = context.savings;
    let mut rest = &zeros[..block / 2];
    while !rest.is_empty() {
        let n = context.write(&mut out, rest).unwrap();
        rest = &rest[n..];
    }
    context.flush(&mut out).unwrap();
    assert_eq!(
        context.savings_span_index,
        context.emitted / span as u64,
        "the flushed block was counted to the span before it"
    );
    assert!(
        context.savings < old_span_savings && context.savings <= (block / 2) as i64,
        "savings {} carry the old span's {old_span_savings}",
        context.savings
    );
}

/// Window size a frame header declares (RFC 8878 3.1.1.1.2).
fn encoder_window_size(frame: &[u8]) -> u64 {
    let (header, _) = crate::decoding::frame::read_frame_header(frame).unwrap();
    header.window_size().unwrap()
}

/// A drain refusing the block a flush or a finish emits fails that call and
/// leaves the context failed, so a later write reports the failure rather than
/// continuing a frame with a block missing.
#[test]
fn a_drain_refusing_the_pending_block_fails_flush_and_finish() {
    for finish in [false, true] {
        let mut context = CompressionContext::new(CompressionLevel::Fastest);
        // The header goes out with the first write; the block is the second.
        let mut drain = FailingWriteOnce::new(2);
        context.write(&mut drain, b"ABCD").unwrap();
        let emitted = if finish {
            context.finish_frame(&mut drain)
        } else {
            context.flush(&mut drain)
        };
        assert!(
            emitted.is_err(),
            "finish {finish}: the refused block must fail the call"
        );
        assert!(
            context.write(&mut drain, b"EFGH").is_err(),
            "finish {finish}: the context must stay failed",
        );
    }
}

/// Write `input` in pieces that end off block boundaries, flushing once
/// partway, and finish the frame.
fn stream_in_pieces<M: Matcher>(
    mut encoder: StreamingEncoder<Vec<u8>, M>,
    input: &[u8],
) -> Vec<u8> {
    for (i, piece) in input.chunks(100_000).enumerate() {
        encoder.write_all(piece).unwrap();
        if i == 0 {
            encoder.flush().unwrap();
        }
    }
    encoder.finish().unwrap()
}

/// What streaming `input` under `tier` writes: frames from the built-in
/// matcher and from one reached only by the trait, and a frame start with one
/// block compressed on its own.
fn streams_under_tier(
    tier: crate::encoding::fastpath::FastpathKernel,
    level: CompressionLevel,
    input: &[u8],
    dict: bool,
) -> Vec<Vec<u8>> {
    use crate::encoding::test_support::{TraitDriver, tier_dictionary};
    let dictionary = || EncoderDictionary::from_dictionary(tier_dictionary());
    let mut streams = Vec::new();

    let mut encoder = StreamingEncoder::new(Vec::new(), level);
    encoder.context.state.copy_kernel = tier;
    if dict {
        encoder.set_encoder_dictionary(dictionary()).unwrap();
    }
    streams.push(stream_in_pieces(encoder, input));

    let mut encoder = StreamingEncoder::new_with_matcher(TraitDriver::new(tier), Vec::new(), level);
    encoder.context.state.copy_kernel = tier;
    if dict {
        encoder.set_encoder_dictionary(dictionary()).unwrap();
    }
    streams.push(stream_in_pieces(encoder, input));

    let mut context = CompressionContext::new(level);
    context.state.copy_kernel = tier;
    if dict {
        context.set_encoder_dictionary(dictionary()).unwrap();
    }
    let mut block = Vec::new();
    context.start_frame(&mut block).unwrap();
    assert!(
        context
            .compress_block(&input[..64 * 1024], &mut block)
            .unwrap()
    );
    streams.push(block);
    streams
}

/// Every tier the CPU can run streams the same frames, with and without a
/// dictionary, at a level of each backend, and every finished frame decodes
/// to its input: the streaming counterpart of the frame compressor's check,
/// over the write, flush, finish and single-block entry points.
#[test]
fn every_tier_streams_the_same_frames() {
    use crate::encoding::test_support::{TIER_LEVELS, tier_dictionary, tier_fixture};
    let input = tier_fixture();
    let tiers = crate::encoding::fastpath::runnable_tiers();
    for level in TIER_LEVELS {
        let level = CompressionLevel::Level(level);
        for dict in [false, true] {
            let reference = streams_under_tier(tiers[0], level, &input, dict);
            // The last entry is one block's content, not a frame.
            for frame in &reference[..reference.len() - 1] {
                let mut decoder = crate::decoding::FrameDecoder::new();
                if dict {
                    decoder.add_dict(tier_dictionary()).unwrap();
                }
                let mut decoded = Vec::with_capacity(input.len());
                decoder.decode_all_to_vec(frame, &mut decoded).unwrap();
                assert!(
                    decoded == input,
                    "{level:?} dict {dict}: a frame does not decode to its input"
                );
            }
            for &tier in &tiers[1..] {
                assert!(
                    streams_under_tier(tier, level, &input, dict) == reference,
                    "{level:?} dict {dict}: tier {tier:?} streamed other bytes than {:?}",
                    tiers[0],
                );
            }
        }
    }
}
