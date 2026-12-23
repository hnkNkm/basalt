//! Host-side checks for the pure helpers in `common`.

use common::{
    char_width, civil_from_days, civil_from_epoch, days_from_civil, dhcp_lease_timers,
    epoch_from_civil, jdict_candidate, jdict_entry, jdict_find_match, jdict_find_suffix,
    jdict_lookup, jdict_validate, text_width, utf8_decode, utf8_encode, utf8_trim_incomplete_len,
    utf8_unit_len, Utf8Accumulator, Utf8Feed, DHCP_DEFAULT_LEASE_SECS,
};

#[test]
fn dhcp_lease_timer_fallbacks_and_clamps() {
    assert_eq!(DHCP_DEFAULT_LEASE_SECS, 86_400);
    assert_eq!(dhcp_lease_timers(86_400, 0, 0), (43_200, 75_600));
    assert_eq!(dhcp_lease_timers(4, 2, 3), (2, 3));
    assert_eq!(dhcp_lease_timers(60, 10, 0), (10, 52));
    assert_eq!(dhcp_lease_timers(60, 0, 30), (30, 30));
    assert_eq!(dhcp_lease_timers(10, 9, 4), (4, 4)); // T1 clamped to T2
    assert_eq!(dhcp_lease_timers(10, 0, 99), (5, 10)); // T2 clamped to lease
    assert_eq!(dhcp_lease_timers(1, 0, 0), (1, 1)); // tiny lease never yields 0
    assert_eq!(dhcp_lease_timers(0, 10, 20), (0, 0)); // no lease, no timers
}

#[test]
fn epoch_zero_and_known_dates() {
    assert_eq!(civil_from_epoch(0), (1970, 1, 1, 0, 0, 0));
    assert_eq!(epoch_from_civil(1970, 1, 1, 0, 0, 0), 0);
    assert_eq!(civil_from_epoch(951_782_400), (2000, 2, 29, 0, 0, 0));
    assert_eq!(epoch_from_civil(2000, 2, 29, 0, 0, 0), 951_782_400);
    assert_eq!(epoch_from_civil(2038, 1, 19, 3, 14, 8), 2_147_483_648);
    assert_eq!(civil_from_epoch(2_147_483_648), (2038, 1, 19, 3, 14, 8));
}

#[test]
fn leap_rules_include_century() {
    assert_eq!(
        days_from_civil(2100, 3, 1) - days_from_civil(2100, 2, 28),
        1
    );
    assert_eq!(
        days_from_civil(2000, 2, 29) - days_from_civil(2000, 2, 28),
        1
    );
    assert_eq!(civil_from_days(days_from_civil(2100, 2, 28)), (2100, 2, 28));
    assert_eq!(civil_from_days(days_from_civil(2000, 2, 29)), (2000, 2, 29));
}

#[test]
fn round_trip_over_a_range() {
    let mut t = 0u64;
    while t < 4_100_000_000 {
        let (y, mo, d, h, mi, s) = civil_from_epoch(t);
        assert_eq!(epoch_from_civil(y, mo, d, h, mi, s), t);
        t += 2_592_000; // 30 days
    }
}

#[test]
fn utf8_decode_strict_valid() {
    assert_eq!(utf8_decode(b""), None);
    assert_eq!(utf8_decode(b"A"), Some((0x41, 1)));
    assert_eq!(utf8_decode("あ".as_bytes()), Some((0x3042, 3)));
    assert_eq!(utf8_decode("漢".as_bytes()), Some((0x6F22, 3)));
    assert_eq!(utf8_decode(&[0xF0, 0x9F, 0x98, 0x80]), Some((0x1F600, 4)));
    // Only the first scalar is decoded; the length is its own byte count.
    assert_eq!(utf8_decode("あb".as_bytes()), Some((0x3042, 3)));
}

#[test]
fn utf8_decode_rejects_malformed() {
    // Truncated and invalid continuation bytes.
    assert_eq!(utf8_decode(&[0xE3]), None);
    assert_eq!(utf8_decode(&[0xE3, 0x81]), None);
    assert_eq!(utf8_decode(&[0xC2]), None);
    assert_eq!(utf8_decode(&[0xF0, 0x9F, 0x98]), None);
    assert_eq!(utf8_decode(&[0xE3, 0x41, 0x82]), None);
    assert_eq!(utf8_decode(&[0x80]), None);
    assert_eq!(utf8_decode(&[0xBF]), None);
    // Overlong forms (2-byte, 3-byte, 4-byte).
    assert_eq!(utf8_decode(&[0xC0, 0x80]), None);
    assert_eq!(utf8_decode(&[0xC1, 0xBF]), None);
    assert_eq!(utf8_decode(&[0xE0, 0x80, 0x80]), None);
    assert_eq!(utf8_decode(&[0xE0, 0x9F, 0xBF]), None);
    assert_eq!(utf8_decode(&[0xF0, 0x80, 0x80, 0x80]), None);
    // UTF-16 surrogates and values above U+10FFFF.
    assert_eq!(utf8_decode(&[0xED, 0xA0, 0x80]), None);
    assert_eq!(utf8_decode(&[0xED, 0xBF, 0xBF]), None);
    assert_eq!(utf8_decode(&[0xF4, 0x90, 0x80, 0x80]), None);
    assert_eq!(utf8_decode(&[0xF5, 0x80, 0x80, 0x80]), None);
    // 5- and 6-byte legacy leads and lone continuation/FF bytes.
    assert_eq!(utf8_decode(&[0xF8, 0x88, 0x80, 0x80, 0x80]), None);
    assert_eq!(utf8_decode(&[0xFC, 0x84, 0x80, 0x80, 0x80, 0x80]), None);
    assert_eq!(utf8_decode(&[0xFF]), None);
}

#[test]
fn utf8_encode_round_trips_and_rejects_invalid() {
    let cases = [
        0x00u32, 0x41, 0x7F, 0x80, 0x7FF, 0x800, 0x3042, 0x6F22, 0xFFFF, 0x10000, 0x10FFFF,
    ];
    for cp in cases {
        let mut out = [0u8; 4];
        let n = utf8_encode(cp, &mut out);
        assert_eq!(utf8_decode(&out[..n]), Some((cp, n)), "cp {cp:#x}");
    }
    let mut out = [0xAAu8; 4];
    assert_eq!(utf8_encode(0xD800, &mut out), 0);
    assert_eq!(utf8_encode(0xDFFF, &mut out), 0);
    assert_eq!(utf8_encode(0x110000, &mut out), 0);
    assert_eq!(out, [0xAA; 4]);
    let mut out = [0u8; 4];
    assert_eq!(utf8_encode(0x3042, &mut out), 3);
    assert_eq!(&out[..3], "あ".as_bytes());
}

#[test]
fn char_width_covers_ascii_wide_and_zero_width() {
    // ASCII printable and narrow high codepoints.
    assert_eq!(char_width(b' ' as u32), 1);
    assert_eq!(char_width(b'A' as u32), 1);
    assert_eq!(char_width(0x00E9), 1); // é
    assert_eq!(char_width(0x1F600), 1); // unknown high codepoint
                                        // Controls and zero-width/combining marks.
    assert_eq!(char_width(0x00), 0);
    assert_eq!(char_width(0x0A), 0);
    assert_eq!(char_width(0x1B), 0);
    assert_eq!(char_width(0x7F), 0);
    assert_eq!(char_width(0x80), 0);
    assert_eq!(char_width(0x9F), 0);
    assert_eq!(char_width(0x0301), 0);
    assert_eq!(char_width(0x200B), 0);
    assert_eq!(char_width(0xFE0F), 0);
    // Kana, kanji and fullwidth forms are 2 columns.
    assert_eq!(char_width(0x3042), 2); // あ
    assert_eq!(char_width(0x30A2), 2); // ア
    assert_eq!(char_width(0x30FC), 2); // ー
    assert_eq!(char_width(0x6F22), 2); // 漢
    assert_eq!(char_width(0x4E00), 2);
    assert_eq!(char_width(0x3000), 2); // ideographic space
    assert_eq!(char_width(0x3001), 2); // 、
    assert_eq!(char_width(0x3400), 2); // CJK ext A
    assert_eq!(char_width(0xF900), 2); // compatibility ideograph
    assert_eq!(char_width(0xFF21), 2); // fullwidth A
    assert_eq!(char_width(0xFF01), 2); // fullwidth !
    assert_eq!(char_width(0xFFE5), 2); // fullwidth yen
    assert_eq!(char_width(0x1100), 2); // Hangul Jamo
}

#[test]
fn utf8_unit_text_width_and_truncation_helpers() {
    assert_eq!(utf8_unit_len(b""), 0);
    assert_eq!(utf8_unit_len(b"a\x80"), 1);
    assert_eq!(utf8_unit_len("あ".as_bytes()), 3);
    assert_eq!(utf8_unit_len(&[0xE3, 0x81, 0x41]), 2);
    assert_eq!(utf8_unit_len(&[0xC0, 0x80, b'x']), 2);
    assert_eq!(utf8_unit_len(&[0x80, 0x80, b'x']), 2);

    assert_eq!(text_width(b""), 0);
    assert_eq!(text_width(b"ab"), 2);
    assert_eq!(text_width(b"a\tb"), 6);
    assert_eq!(text_width("あいう".as_bytes()), 6);
    assert_eq!(text_width("A漢".as_bytes()), 3);
    assert_eq!(text_width(&[0xE3, 0x81]), 1); // malformed tail renders as ?
    assert_eq!(text_width(&[0xEF, 0xBF, 0xBD]), 1); // U+FFFD narrow fallback
    assert_eq!(text_width(&[0x80, 0x80]), 1); // stray continuation run
    assert_eq!(text_width("e\u{0301}".as_bytes()), 1); // combining mark = 0

    assert_eq!(utf8_trim_incomplete_len("あ漢".as_bytes()), 6);
    assert_eq!(utf8_trim_incomplete_len("あ".as_bytes()), 3);
    assert_eq!(utf8_trim_incomplete_len(&[b'a', 0xE3]), 1);
    assert_eq!(utf8_trim_incomplete_len(&[b'a', 0xE3, 0x81]), 1);
    assert_eq!(utf8_trim_incomplete_len(&[b'a', 0xE3, 0x81, 0x41]), 4);
    assert_eq!(utf8_trim_incomplete_len(&[0xF0, 0x9F, 0x98]), 0);
    assert_eq!(utf8_trim_incomplete_len(&[b'a', 0x80]), 2);
}

#[test]
fn utf8_accumulator_spans_calls_and_reports_retry() {
    let mut acc = Utf8Accumulator::new();
    assert!(!acc.pending());
    assert_eq!(acc.feed(0xE3), Utf8Feed::Pending);
    assert_eq!(acc.feed(0x81), Utf8Feed::Pending);
    assert_eq!(
        acc.feed(0x82),
        Utf8Feed::Scalar([0xE3, 0x81, 0x82, 0], 3, 0x3042)
    );
    assert!(!acc.pending());
    // Interrupted sequence: emit invalid retry for the ASCII byte.
    assert_eq!(acc.feed(0xE3), Utf8Feed::Pending);
    assert_eq!(acc.feed(b'a'), Utf8Feed::Invalid { retry: true });
    assert!(!acc.pending());
    // Bad lead and complete overlong sequence are consumed as invalid.
    assert_eq!(acc.feed(0xC0), Utf8Feed::Invalid { retry: false });
    assert_eq!(acc.feed(0xE0), Utf8Feed::Pending);
    assert_eq!(acc.feed(0x80), Utf8Feed::Pending);
    assert_eq!(acc.feed(0x80), Utf8Feed::Invalid { retry: false });
}

fn make_jdict(entries: &[(&str, &[&str])]) -> Vec<u8> {
    let count = entries.len();
    let index_off = 16usize;
    let blob_off = (index_off + count * 12 + 3) & !3;
    let mut blob = vec![0u8; blob_off];
    let mut roffs = Vec::new();
    for (reading, _) in entries {
        roffs.push(blob.len());
        blob.extend_from_slice(reading.as_bytes());
    }
    let mut doffs = Vec::new();
    let mut ccounts = Vec::new();
    for (_, cands) in entries {
        doffs.push(blob.len());
        for cand in *cands {
            assert!(!cand.is_empty() && cand.len() <= 120);
            blob.push(cand.len() as u8);
            blob.extend_from_slice(cand.as_bytes());
        }
        ccounts.push(cands.len() as u16);
    }
    let mut out = vec![0u8; blob_off];
    out[0..4].copy_from_slice(b"JDIC");
    out[4..6].copy_from_slice(&1u16.to_le_bytes());
    out[6..8].copy_from_slice(&0u16.to_le_bytes());
    out[8..12].copy_from_slice(&(count as u32).to_le_bytes());
    out[12..16].copy_from_slice(&(index_off as u32).to_le_bytes());
    for i in 0..count {
        let off = index_off + i * 12;
        out[off..off + 4].copy_from_slice(&(roffs[i] as u32).to_le_bytes());
        out[off + 4..off + 8].copy_from_slice(&(doffs[i] as u32).to_le_bytes());
        let reading_len = entries[i].0.len() as u16;
        out[off + 8..off + 10].copy_from_slice(&reading_len.to_le_bytes());
        out[off + 10..off + 12].copy_from_slice(&ccounts[i].to_le_bytes());
    }
    out.extend_from_slice(&blob[blob_off..]);
    out
}

#[test]
fn jdict_synthetic_lookup_candidates_and_suffixes() {
    let dict = make_jdict(&[
        ("かんじ", &["漢字", "感じ"]),
        ("きょう", &["今日", "京"]),
        ("にほんご", &["日本語"]),
        ("は", &["刃", "歯"]),
    ]);
    assert!(jdict_validate(&dict));
    let e = jdict_lookup(&dict, "かんじ".as_bytes()).unwrap();
    assert_eq!(e.reading, "かんじ".as_bytes());
    assert_eq!(e.cand_count, 2);
    assert_eq!(jdict_candidate(&dict, e, 0), Some("漢字".as_bytes()));
    assert_eq!(jdict_candidate(&dict, e, 1), Some("感じ".as_bytes()));
    assert_eq!(jdict_candidate(&dict, e, 2), None);
    assert!(jdict_lookup(&dict, "ぬぬ".as_bytes()).is_none());
    assert!(jdict_lookup(&dict, b"").is_none());
    assert!(jdict_entry(&dict, 4).is_none());

    // Suffix-only helper: あにほんご -> にほんご starting after あ.
    let text = "あにほんご".as_bytes();
    let (start, e) = jdict_find_suffix(&dict, text, text.len()).unwrap();
    assert_eq!(start, "あ".len());
    assert_eq!(e.reading, "にほんご".as_bytes());

    // Longest substring within the trailing run handles both leftovers.
    let (s, en, e) = jdict_find_match(&dict, text, text.len()).unwrap();
    assert_eq!((s, en), ("あ".len(), text.len()));
    assert_eq!(e.reading, "にほんご".as_bytes());
    let text = "きょうは".as_bytes();
    let (s, en, e) = jdict_find_match(&dict, text, text.len()).unwrap();
    assert_eq!((s, en), (0, "きょう".len()));
    assert_eq!(jdict_candidate(&dict, e, 0), Some("今日".as_bytes()));

    // Non-hiragana before the run stops the scan; unknown run has no match.
    let text = "xきょう".as_bytes();
    let (s, en, e) = jdict_find_match(&dict, text, text.len()).unwrap();
    assert_eq!((s, en), (1, text.len()));
    assert_eq!(e.reading, "きょう".as_bytes());
    assert!(jdict_find_match(&dict, "ぬぬ".as_bytes(), 6).is_none());

    // Malformed/truncated/unsorted data is rejected without panicking.
    assert!(!jdict_validate(&dict[..10]));
    let mut bad = dict.clone();
    bad[0] = b'X';
    assert!(!jdict_validate(&bad));
    assert!(jdict_lookup(&bad, "かんじ".as_bytes()).is_none());
    let mut trunc = dict.clone();
    trunc.pop();
    assert!(!jdict_validate(&trunc));
    let unsorted = make_jdict(&[("ん", &["ん"]), ("あ", &["亜"])]);
    assert!(!jdict_validate(&unsorted));
}

#[test]
fn jdict_real_asset_parses_and_matches() {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../assets/jdict.bin"))
        .expect("assets/jdict.bin");
    assert!(jdict_validate(&raw));
    let e = jdict_lookup(&raw, "にほんご".as_bytes()).unwrap();
    assert_eq!(jdict_candidate(&raw, e, 0), Some("日本語".as_bytes()));
    assert_eq!(jdict_candidate(&raw, e, 1), None);
    let e = jdict_lookup(&raw, "かんじ".as_bytes()).unwrap();
    assert_eq!(jdict_candidate(&raw, e, 0), Some("漢字".as_bytes()));
    assert_eq!(jdict_candidate(&raw, e, 1), Some("感じ".as_bytes()));
    assert_eq!(jdict_candidate(&raw, e, 2), None);
    let e = jdict_lookup(&raw, "がっこう".as_bytes()).unwrap();
    assert_eq!(jdict_candidate(&raw, e, 0), Some("学校".as_bytes()));
    assert_eq!(jdict_candidate(&raw, e, 1), Some("學校".as_bytes()));
    let e = jdict_lookup(&raw, "しゃいん".as_bytes()).unwrap();
    assert_eq!(jdict_candidate(&raw, e, 0), Some("社員".as_bytes()));
    assert_eq!(jdict_candidate(&raw, e, 1), Some("社印".as_bytes()));

    let text = "あにほんご".as_bytes();
    let (s, en, e) = jdict_find_match(&raw, text, text.len()).unwrap();
    assert_eq!((s, en), ("あ".len(), text.len()));
    assert_eq!(jdict_candidate(&raw, e, 0), Some("日本語".as_bytes()));
    let text = "きょうは".as_bytes();
    let (s, en, e) = jdict_find_match(&raw, text, text.len()).unwrap();
    assert_eq!((s, en), (0, "きょう".len()));
    assert_eq!(jdict_candidate(&raw, e, 0), Some("今日".as_bytes()));
}
