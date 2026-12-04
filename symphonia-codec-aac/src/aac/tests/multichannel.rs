// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_core::audio::{Audio, Channels, Position, layouts};
use symphonia_core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::errors::{Error, Result};
use symphonia_core::packet::PacketRef;
use symphonia_core::units::{Duration, Timestamp};

use crate::aac::common::ONLY_LONG_SEQUENCE;
use crate::aac::{AacDecoder, ElementWidth};

const ID_SCE: u32 = 0;
const ID_CPE: u32 = 1;
const ID_LFE: u32 = 3;
const ID_END: u32 = 7;

const GLOBAL_GAIN: u32 = 100;

// Values of ms_mask_present (ISO/IEC 14496-3:2001, 4.6.8.1.2).
const MS_MASK_NONE: u32 = 0;
const MS_MASK_PER_BAND: u32 = 1;
const MS_MASK_ALL: u32 = 2;

/// Whether the two channels of a channel_pair_element() share one ics_info() (`common_window`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Window {
    Separate,
    Common,
}

struct ElementSpec {
    id: u32,
    speakers: &'static [Position],
}

/// Syntactic elements and their speakers, in bitstream order (ISO/IEC 14496-3:2001, Table 1.11).
fn elements(config: u32) -> &'static [ElementSpec] {
    match config {
        1 => &[ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_CENTER] }],
        2 => {
            &[ElementSpec { id: ID_CPE, speakers: &[Position::FRONT_LEFT, Position::FRONT_RIGHT] }]
        }
        3 => &[
            ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_CENTER] },
            ElementSpec { id: ID_CPE, speakers: &[Position::FRONT_LEFT, Position::FRONT_RIGHT] },
        ],
        4 => &[
            ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_CENTER] },
            ElementSpec { id: ID_CPE, speakers: &[Position::FRONT_LEFT, Position::FRONT_RIGHT] },
            ElementSpec { id: ID_SCE, speakers: &[Position::REAR_CENTER] },
        ],
        5 => &[
            ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_CENTER] },
            ElementSpec { id: ID_CPE, speakers: &[Position::FRONT_LEFT, Position::FRONT_RIGHT] },
            ElementSpec { id: ID_CPE, speakers: &[Position::REAR_LEFT, Position::REAR_RIGHT] },
        ],
        6 => &[
            ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_CENTER] },
            ElementSpec { id: ID_CPE, speakers: &[Position::FRONT_LEFT, Position::FRONT_RIGHT] },
            ElementSpec { id: ID_CPE, speakers: &[Position::REAR_LEFT, Position::REAR_RIGHT] },
            ElementSpec { id: ID_LFE, speakers: &[Position::LFE1] },
        ],
        7 => &[
            ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_CENTER] },
            ElementSpec {
                id: ID_CPE,
                speakers: &[Position::FRONT_LEFT_CENTER, Position::FRONT_RIGHT_CENTER],
            },
            ElementSpec { id: ID_CPE, speakers: &[Position::FRONT_LEFT, Position::FRONT_RIGHT] },
            ElementSpec { id: ID_CPE, speakers: &[Position::REAR_LEFT, Position::REAR_RIGHT] },
            ElementSpec { id: ID_LFE, speakers: &[Position::LFE1] },
        ],
        _ => unreachable!(),
    }
}

fn lc_asc(config: u32) -> BitWriter {
    let mut asc = BitWriter::default();
    asc.put(2, 5); // audioObjectType = AAC LC
    asc.put(7, 4); // samplingFrequencyIndex = 22050 Hz
    asc.put(config, 4);
    asc.put(0, 3); // GASpecificConfig()
    asc
}

fn put_element(w: &mut BitWriter, elem: &ElementSpec, tag: u32, active: Position, window: Window) {
    w.put(elem.id, 3);
    w.put(tag, 4);
    // Only a channel_pair_element() can have a common window.
    let window = if elem.id == ID_CPE { window } else { Window::Separate };
    if elem.id == ID_CPE {
        w.put_bool(window == Window::Common);
        if window == Window::Common {
            put_ics_info(w, 8);
            // Bands coded by PNS are never M/S decoded; ms_used correlates their noise instead
            // if both channels are noise (4.6.13.3).
            w.put(MS_MASK_ALL, 2);
        }
    }
    for &speaker in elem.speakers {
        put_ics(w, GLOBAL_GAIN, active.contains(speaker), window);
    }
}

#[test]
fn verify_lc_speaker_mapping() {
    for config in 1..=7 {
        for &active in elements(config).iter().flat_map(|elem| elem.speakers) {
            let asc_decoder = new_decoder_asc(lc_asc(config)).unwrap();
            let channels = asc_decoder.codec_params().channels.clone().unwrap();
            for mut dec in [asc_decoder, new_decoder(channels).unwrap()] {
                let mut w = BitWriter::default();
                for (tag, elem) in elements(config).iter().enumerate() {
                    put_element(&mut w, elem, tag as u32, active, Window::Separate);
                }
                decode(&mut dec, &finish(w)).unwrap();

                for &speaker in elements(config).iter().flat_map(|elem| elem.speakers) {
                    let samples = dec.buf.plane_by_position(speaker).unwrap();
                    assert_eq!(
                        samples.len(),
                        1024,
                        "config={config}, active={active:?}, speaker={speaker:?}"
                    );
                    assert!(
                        samples.iter().all(|sample| sample.is_finite()),
                        "config={config}, active={active:?}, speaker={speaker:?}: not finite"
                    );
                    assert_eq!(
                        energy(samples) > 0.0,
                        speaker == active,
                        "config={config}, active={active:?}, speaker={speaker:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn verify_multichannel_common_window_cpe() {
    for config in 2..=7 {
        let all_speakers: Vec<Position> =
            elements(config).iter().flat_map(|elem| elem.speakers).copied().collect();

        // Single active speaker per frame: verifies common_window CPE decoding routes each
        // channel cleanly without M/S leaking PNS noise into the silent sibling channel.
        for &active in &all_speakers {
            let mut dec = new_decoder_asc(lc_asc(config)).unwrap();
            let mut w = BitWriter::default();
            for (tag, elem) in elements(config).iter().enumerate() {
                put_element(&mut w, elem, tag as u32, active, Window::Common);
            }
            decode(&mut dec, &finish(w)).unwrap();

            for &speaker in &all_speakers {
                let samples = dec.buf.plane_by_position(speaker).unwrap();
                assert!(
                    samples.iter().all(|sample| sample.is_finite()),
                    "config={config}, active={active:?}, speaker={speaker:?} had non-finite samples"
                );
                assert_eq!(
                    energy(samples) > 0.0,
                    speaker == active,
                    "common_window config={config}, active={active:?}, speaker={speaker:?}"
                );
            }
        }

        // All speakers active simultaneously with common_window = true. The two channels of a
        // pair are then both noise coded with ms_used set, so they must carry the same noise
        // (4.6.13.3), while channels of different elements must not.
        let mut dec = new_decoder_asc(lc_asc(config)).unwrap();
        let all_active = all_speakers.iter().copied().fold(Position::empty(), |acc, p| acc | p);
        let mut w = BitWriter::default();
        for (tag, elem) in elements(config).iter().enumerate() {
            put_element(&mut w, elem, tag as u32, all_active, Window::Common);
        }
        decode(&mut dec, &finish(w)).unwrap();

        for (i, &speaker_a) in all_speakers.iter().enumerate() {
            let samples_a = dec.buf.plane_by_position(speaker_a).unwrap();
            assert!(
                energy(samples_a) > 0.0,
                "common_window config={config}, speaker={speaker_a:?} should be non-silent"
            );
            for &speaker_b in &all_speakers[i + 1..] {
                let samples_b = dec.buf.plane_by_position(speaker_b).unwrap();
                let same_pair = elements(config).iter().any(|elem| {
                    elem.speakers.contains(&speaker_a) && elem.speakers.contains(&speaker_b)
                });
                if same_pair {
                    assert!(
                        samples_a == samples_b,
                        "config={config}, pair {speaker_a:?}/{speaker_b:?}: uncorrelated noise"
                    );
                }
                else {
                    assert!(
                        samples_a != samples_b,
                        "config={config}, {speaker_a:?} and {speaker_b:?}: identical noise"
                    );
                }
            }
        }
    }
}

#[test]
fn verify_multichannel_pns_uncorrelated() {
    for config in 3..=7 {
        let mut dec = new_decoder_asc(lc_asc(config)).unwrap();
        let all_speakers: Vec<Position> =
            elements(config).iter().flat_map(|elem| elem.speakers).copied().collect();
        let active = all_speakers.iter().copied().fold(Position::empty(), |acc, p| acc | p);

        let mut w = BitWriter::default();
        for (tag, elem) in elements(config).iter().enumerate() {
            put_element(&mut w, elem, tag as u32, active, Window::Separate);
        }
        decode(&mut dec, &finish(w)).unwrap();

        for (i, &speaker_a) in all_speakers.iter().enumerate() {
            let samples_a = dec.buf.plane_by_position(speaker_a).unwrap();
            assert!(
                energy(samples_a) > 0.0,
                "config={config}, speaker={speaker_a:?} should be non-silent"
            );
            for &speaker_b in &all_speakers[i + 1..] {
                let samples_b = dec.buf.plane_by_position(speaker_b).unwrap();
                assert_ne!(
                    samples_a, samples_b,
                    "config={config}, speakers {speaker_a:?} and {speaker_b:?} produced identical PNS noise"
                );
            }
        }
    }
}

#[test]
fn verify_pns_correlation_follows_ms_used() {
    // ms_mask_present, the ms_used flags that follow it, and whether the noise is correlated.
    let cases: [(u32, &[bool], bool); 4] = [
        (MS_MASK_NONE, &[], false),
        (MS_MASK_PER_BAND, &[false; 8], false),
        (MS_MASK_PER_BAND, &[true; 8], true),
        (MS_MASK_ALL, &[], true),
    ];

    for (ms_mask_present, ms_used, correlated) in cases {
        let mut dec = new_decoder_asc(lc_asc(2)).unwrap();
        let mut w = BitWriter::default();
        put_noise_cpe(&mut w, ms_mask_present, ms_used, [GLOBAL_GAIN; 2]);
        decode(&mut dec, &finish(w)).unwrap();

        let left = dec.buf.plane_by_position(Position::FRONT_LEFT).unwrap();
        let right = dec.buf.plane_by_position(Position::FRONT_RIGHT).unwrap();
        assert!(
            energy(left) > 0.0 && energy(right) > 0.0,
            "ms_mask_present={ms_mask_present}, ms_used={ms_used:?}: channels should be non-silent"
        );
        assert!(
            (left == right) == correlated,
            "ms_mask_present={ms_mask_present}, ms_used={ms_used:?}, want correlated={correlated}"
        );
    }
}

#[test]
fn verify_correlated_pns_keeps_channel_noise_energy() {
    // The right channel is coded 4 noise energy steps (6 dB) above the left channel, so it must
    // carry the noise of the left channel at twice the amplitude.
    let mut dec = new_decoder_asc(lc_asc(2)).unwrap();
    let mut w = BitWriter::default();
    put_noise_cpe(&mut w, MS_MASK_ALL, &[], [GLOBAL_GAIN, GLOBAL_GAIN + 4]);
    decode(&mut dec, &finish(w)).unwrap();

    let left = dec.buf.plane_by_position(Position::FRONT_LEFT).unwrap();
    let right = dec.buf.plane_by_position(Position::FRONT_RIGHT).unwrap();
    let peak = left.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    assert!(peak > 0.0, "the left channel should be non-silent");

    for (i, (l, r)) in left.iter().zip(right).enumerate() {
        assert!((r - 2.0 * l).abs() <= 1e-4 * peak, "sample {i}: left={l}, right={r}");
    }
}

#[test]
fn verify_correlated_pns_keeps_lcg_in_step() {
    // The right channel of a correlated band still draws a random vector of its own, so that the
    // LCG stays in step with decoders that generate independent noise for every band, such as
    // ffmpeg. The noise that follows, here the left channel of the next frame, must therefore be
    // the same whether the pair is correlated or not.
    let decode_left = |ms_mask_present| {
        let mut dec = new_decoder_asc(lc_asc(2)).unwrap();
        let mut w = BitWriter::default();
        put_noise_cpe(&mut w, ms_mask_present, &[], [GLOBAL_GAIN; 2]);
        let packet = finish(w);
        decode(&mut dec, &packet).unwrap();
        decode(&mut dec, &packet).unwrap();
        dec.buf.plane_by_position(Position::FRONT_LEFT).unwrap().to_vec()
    };

    assert!(
        decode_left(MS_MASK_NONE) == decode_left(MS_MASK_ALL),
        "correlated noise changed the noise that follows it"
    );
}

#[test]
fn verify_incomplete_frames_rejected() {
    let mut dec = new_decoder_asc(lc_asc(6)).unwrap();

    // Prime the output buffer with a valid 5.1 frame so unwritten planes would hold stale audio.
    let mut full = BitWriter::default();
    for (tag, elem) in elements(6).iter().enumerate() {
        put_element(&mut full, elem, tag as u32, Position::LFE1, Window::Separate);
    }
    let full_packet = finish(full);
    decode(&mut dec, &full_packet).unwrap();

    // Empty packet.
    assert!(matches!(decode(&mut dec, &[]), Err(Error::DecodeError(_))));
    assert_eq!(dec.buf.frames(), 0);

    // ID_END-only packet.
    let term_only = finish(BitWriter::default());
    assert!(matches!(decode(&mut dec, &term_only), Err(Error::DecodeError(_))));
    assert_eq!(dec.buf.frames(), 0);

    // Partial packet containing only the first SCE element (1 of 6 channels).
    let mut partial = BitWriter::default();
    let fc = ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_CENTER] };
    put_element(&mut partial, &fc, 0, Position::FRONT_CENTER, Window::Separate);
    let partial_packet = finish(partial);
    assert!(matches!(decode(&mut dec, &partial_packet), Err(Error::DecodeError(_))));
    assert_eq!(dec.buf.frames(), 0);

    // Subsequent valid 5.1 frames still decode cleanly.
    decode(&mut dec, &full_packet).unwrap();
    assert_eq!(dec.buf.frames(), 1024);
}

#[test]
fn verify_invalid_channel_pairs() {
    let mut dec = new_decoder_asc(lc_asc(6)).unwrap();
    assert_eq!(dec.elements.len(), 4);
    assert!(
        matches!(dec.check_element(0, 0, ElementWidth::Pair), Err(Error::DecodeError(_))),
        "a pair cannot take the place of the center SCE"
    );
    assert!(
        matches!(dec.check_element(1, 1, ElementWidth::Single), Err(Error::DecodeError(_))),
        "an SCE cannot take the place of a CPE"
    );
    assert!(
        matches!(dec.check_element(0, 5, ElementWidth::Pair), Err(Error::DecodeError(_))),
        "a pair cannot start at the final channel"
    );
    assert!(
        matches!(dec.check_element(0, 6, ElementWidth::Single), Err(Error::DecodeError(_))),
        "an element cannot start past the final channel"
    );
    assert!(
        matches!(dec.check_element(4, 0, ElementWidth::Single), Err(Error::DecodeError(_))),
        "a fixed layout cannot gain an element"
    );
    assert_eq!(dec.elements.len(), 4, "rejected elements must not be added");

    let mut stereo = new_decoder_asc(lc_asc(2)).unwrap();
    assert!(
        matches!(stereo.check_element(0, 1, ElementWidth::Pair), Err(Error::DecodeError(_))),
        "a pair cannot start at the final channel"
    );
    assert!(
        matches!(stereo.check_element(0, 2, ElementWidth::Single), Err(Error::DecodeError(_))),
        "an element cannot start past the final channel"
    );
    assert!(stereo.elements.is_empty(), "rejected elements must not be learned");
}

#[test]
fn verify_wrong_element_types_rejected() {
    let mut dec = new_decoder_asc(lc_asc(6)).unwrap();
    // 6x ID_SCE is invalid for the predefined 5.1 layout (SCE, CPE, CPE, LFE).
    let mut w = BitWriter::default();
    let sce = ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_CENTER] };
    for tag in 0..6 {
        put_element(&mut w, &sce, tag, Position::empty(), Window::Separate);
    }
    assert!(matches!(decode(&mut dec, &finish(w)), Err(Error::DecodeError(_))));
}

#[test]
fn verify_corrupt_initial_packet_does_not_poison_decoder() {
    // 5.1: an all-zero packet parses an SCE then fails at the CPE slot; valid packets must
    // still decode both before and after reset().
    let mut dec51 = new_decoder_asc(lc_asc(6)).unwrap();
    assert!(decode(&mut dec51, &[0u8; 8]).is_err());

    let mut valid51 = BitWriter::default();
    for (tag, elem) in elements(6).iter().enumerate() {
        put_element(&mut valid51, elem, tag as u32, Position::FRONT_LEFT, Window::Separate);
    }
    let valid51_packet = finish(valid51);
    decode(&mut dec51, &valid51_packet).unwrap();
    dec51.reset();
    decode(&mut dec51, &valid51_packet).unwrap();

    // 2-channel: an all-zero packet starts pushing an SCE before hitting EOF; pairs must roll
    // back so a subsequent stereo CPE packet succeeds, and reset() allows switching between
    // stereo (1x CPE) and dual-mono (2x SCE).
    let mut dec2 = new_decoder_asc(lc_asc(2)).unwrap();
    assert!(decode(&mut dec2, &[0u8; 5]).is_err());
    assert!(dec2.elements.is_empty());

    let mut stereo = BitWriter::default();
    let stereo_cpe =
        ElementSpec { id: ID_CPE, speakers: &[Position::FRONT_LEFT, Position::FRONT_RIGHT] };
    put_element(&mut stereo, &stereo_cpe, 0, Position::FRONT_LEFT, Window::Separate);
    decode(&mut dec2, &finish(stereo)).unwrap();

    dec2.reset();
    let mut dual_mono = BitWriter::default();
    let left_sce = ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_LEFT] };
    let right_sce = ElementSpec { id: ID_SCE, speakers: &[Position::FRONT_RIGHT] };
    put_element(&mut dual_mono, &left_sce, 0, Position::FRONT_LEFT, Window::Separate);
    put_element(&mut dual_mono, &right_sce, 1, Position::FRONT_RIGHT, Window::Separate);
    decode(&mut dec2, &finish(dual_mono)).unwrap();
}

#[derive(Default)]
struct BitWriter {
    buf: Vec<u8>,
    len: usize,
}

impl BitWriter {
    fn put(&mut self, value: u32, bits: u32) {
        for i in (0..bits).rev() {
            if self.len % 8 == 0 {
                self.buf.push(0);
            }
            if (value >> i) & 1 != 0 {
                self.buf[self.len / 8] |= 0x80 >> (self.len % 8);
            }
            self.len += 1;
        }
    }

    fn put_bool(&mut self, value: bool) {
        self.put(u32::from(value), 1);
    }

    /// Pad with zero bits to a byte boundary and return the bytes.
    fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

fn put_ics_info(w: &mut BitWriter, max_sfb: u32) {
    w.put_bool(false); // ics_reserved_bit
    w.put(u32::from(ONLY_LONG_SEQUENCE), 2); // window_sequence
    w.put_bool(false); // window_shape
    w.put(max_sfb, 6); // max_sfb
    w.put_bool(false); // predictor_data_present
}

/// Write an individual_channel_stream() (Table 4.44) with a single long window.
///
/// If `noise` is false, the channel is silent (`max_sfb = 0`, or a `ZERO_HCB` section with a
/// common window). Otherwise, the first 8 scalefactor bands are coded by perceptual noise
/// substitution (4.6.13), such that the channel carries a low frequency noise signal whose
/// energy follows `global_gain`.
fn put_ics(w: &mut BitWriter, global_gain: u32, noise: bool, window: Window) {
    w.put(global_gain, 8);
    if window == Window::Separate {
        put_ics_info(w, if noise { 8 } else { 0 });
    }
    if noise {
        // section_data(): one section of 8 bands coded with NOISE_HCB.
        w.put(13, 4);
        w.put(8, 5);
        // scale_factor_data(): the first noise energy is coded with 9 bits (offset 256), the
        // others are Huffman coded differences of zero (codeword '0').
        w.put(256 + 100, 9);
        for _ in 1..8 {
            w.put(0, 1);
        }
    }
    else if window == Window::Common {
        // section_data(): one section of 8 bands coded with ZERO_HCB.
        w.put(0, 4);
        w.put(8, 5);
    }
    w.put_bool(false); // pulse_data_present
    w.put_bool(false); // tns_data_present
    w.put_bool(false); // gain_control_data_present
}

/// Write a channel_pair_element() (Table 4.5) with a common window, in which both channels code
/// their first 8 scalefactor bands by perceptual noise substitution.
///
/// `ms_used` holds the flags that follow an `ms_mask_present` of `MS_MASK_PER_BAND`, one per
/// band, and is empty otherwise. `global_gains` sets the noise energy of the left and right
/// channels.
fn put_noise_cpe(
    w: &mut BitWriter,
    ms_mask_present: u32,
    ms_used: &[bool],
    global_gains: [u32; 2],
) {
    w.put(ID_CPE, 3);
    w.put(0, 4); // element_instance_tag
    w.put_bool(true); // common_window
    put_ics_info(w, 8);
    w.put(ms_mask_present, 2);
    for &used in ms_used {
        w.put_bool(used);
    }
    for global_gain in global_gains {
        let noise = true;
        put_ics(w, global_gain, noise, Window::Common);
    }
}

/// Write ID_END and return the raw_data_block().
fn finish(mut w: BitWriter) -> Vec<u8> {
    w.put(ID_END, 3);
    w.into_bytes()
}

fn new_decoder_asc(asc: BitWriter) -> Result<AacDecoder> {
    AacDecoder::try_new(
        AudioCodecParameters::new()
            .for_codec(CODEC_ID_AAC)
            .with_extra_data(asc.into_bytes().into_boxed_slice()),
        &AudioDecoderOptions::default(),
    )
}

fn decode(dec: &mut AacDecoder, data: &[u8]) -> Result<()> {
    dec.decode_ref(&PacketRef::new(0, Timestamp::new(0), Duration::new(1024), data)).map(|_| ())
}

fn energy(samples: &[f32]) -> f64 {
    samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum()
}

fn new_decoder(channels: Channels) -> Result<AacDecoder> {
    AacDecoder::try_new(
        AudioCodecParameters::new()
            .for_codec(CODEC_ID_AAC)
            .with_sample_rate(22050)
            .with_channels(channels),
        &AudioDecoderOptions::default(),
    )
}

#[test]
fn verify_unsupported_layouts() {
    for channels in [
        Channels::None,
        Channels::Discrete(0),
        Channels::Discrete(6),
        Channels::Ambisonic(1),
        layouts::CHANNEL_LAYOUT_AAC_QUADRAPHONIC,
        layouts::CHANNEL_LAYOUT_AAC_6P1,
        layouts::CHANNEL_LAYOUT_7P1,
    ] {
        let res = new_decoder(channels.clone());
        assert!(
            matches!(res, Err(Error::Unsupported(_))),
            "expected Unsupported for layout {channels:?}, got {:?}",
            res.err()
        );
    }
    // Preserve support for callers providing only a mono or stereo channel count.
    for count in [1, 2] {
        let res = new_decoder(Channels::Discrete(count));
        assert!(res.is_ok(), "expected Discrete({count}) to be supported, got {:?}", res.err());
    }
}
