//! G.711 μ-law, the phone audio Twilio streams and GPT-Live takes as `audio/pcmu`: Cataly passes
//! it through unchanged and decodes it only to tell speech from silence.

/// Mean absolute level above which a frame counts as speech (16-bit scale).
pub(crate) const SPEECH_LEVEL: u32 = 600;

/// One μ-law byte as a 16-bit sample (ITU-T G.711).
pub(crate) fn decode(byte: u8) -> i16 {
    let u = !byte;
    let exponent = (u >> 4) & 0x07;
    let mantissa = i32::from(u & 0x0f);
    let magnitude = (((mantissa << 3) + 0x84) << exponent) - 0x84;
    let sample = if u & 0x80 == 0 { magnitude } else { -magnitude };
    i16::try_from(sample).unwrap_or(0)
}

/// Whether a frame of μ-law bytes holds speech.
pub(crate) fn voiced(frame: &[u8]) -> bool {
    if frame.is_empty() {
        return false;
    }
    let sum: u64 = frame
        .iter()
        .map(|b| u64::from(decode(*b).unsigned_abs()))
        .sum();
    sum / frame.len() as u64 > u64::from(SPEECH_LEVEL)
}

/// One μ-law byte for a 16-bit sample (tests build speech-like frames with it).
#[cfg(test)]
pub(crate) fn encode(sample: i16) -> u8 {
    const BIAS: i32 = 0x84;
    let mut s = i32::from(sample);
    let sign = if s < 0 {
        s = -s;
        0x80
    } else {
        0
    };
    s = (s + BIAS).min(0x7fff);
    let mut exponent = 7;
    while exponent > 0 && s & (0x4000 >> (7 - exponent)) == 0 {
        exponent -= 1;
    }
    let mantissa = (s >> (exponent + 3)) & 0x0f;
    !(u8::try_from(sign | (exponent << 4) | mantissa).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_and_speech_are_told_apart() {
        assert_eq!(decode(0xff), 0);
        assert_eq!(decode(0x7f), 0);
        assert!(!voiced(&[0xff; 160]));
        let loud: Vec<u8> = (0..160)
            .map(|i| encode(if i % 2 == 0 { 4000 } else { -4000 }))
            .collect();
        assert!(voiced(&loud));
        for s in [-8000i16, -100, 0, 100, 8000] {
            let back = decode(encode(s));
            assert!(
                (i32::from(back) - i32::from(s)).abs() <= i32::from(s).abs() / 8 + 8,
                "{s} {back}"
            );
        }
    }
}
