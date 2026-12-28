use std::sync::Arc;

/// Upper bound on one encoded H.264 access unit accepted by `send_video`.
const MAX_VIDEO_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Converts an Annex B or AVCC H.264 access unit into Annex B bytes for str0m's `H264Packetizer`.
/// Returns `None` for empty, oversized, or structurally invalid frames.
pub(crate) fn normalize_to_annex_b(frame: &[u8]) -> Option<Arc<[u8]>> {
    if frame.is_empty() || frame.len() > MAX_VIDEO_FRAME_BYTES {
        return None;
    }

    // Standard 4-byte Annex B start code (`00 00 00 01`) is checked first so it cannot be
    // mistaken for a 1-byte AVCC NAL unit.
    if starts_with_annex_b_4(frame) {
        return has_valid_first_nalu(&frame[4..]).then(|| Arc::from(frame));
    }

    // Check strict AVCC (4-byte BE length prefixes covering the entire buffer) before 3-byte
    // Annex B, because a 256..=511 byte AVCC NALU begins with `00 00 01 xx`.
    if let Some(annex_b) = parse_avcc(frame) {
        return Some(annex_b);
    }

    if starts_with_annex_b_3(frame) {
        return has_valid_first_nalu(&frame[3..]).then(|| Arc::from(frame));
    }

    // Leading padding zeros before a start code (e.g. `00 00 00 00 01 ...`).
    if let Some(offset) = leading_zero_annex_b_offset(frame) {
        return has_valid_first_nalu(&frame[offset..]).then(|| Arc::from(frame));
    }

    None
}

fn starts_with_annex_b_4(b: &[u8]) -> bool {
    b.len() > 4 && b[..4] == [0x00, 0x00, 0x00, 0x01]
}

fn starts_with_annex_b_3(b: &[u8]) -> bool {
    b.len() > 3 && b[..3] == [0x00, 0x00, 0x01]
}

fn leading_zero_annex_b_offset(b: &[u8]) -> Option<usize> {
    let zeros = b.iter().take_while(|&&byte| byte == 0).count();
    if zeros >= 2 && b.get(zeros) == Some(&0x01) && b.len() > zeros + 1 { Some(zeros + 1) } else { None }
}

fn has_valid_first_nalu(after_start_code: &[u8]) -> bool {
    after_start_code.first().is_some_and(|&hdr| is_valid_nalu_header(hdr))
}

fn is_valid_nalu_header(hdr: u8) -> bool {
    // forbidden_zero_bit == 0 and standard H.264 NAL unit types 1..=23 (excluding RTP-only 24..=31).
    (hdr & 0x80) == 0 && (1..=23).contains(&(hdr & 0x1f))
}

fn parse_avcc(frame: &[u8]) -> Option<Arc<[u8]>> {
    let mut offset = 0usize;
    let mut nalu_count = 0usize;
    let mut out = Vec::with_capacity(frame.len().saturating_add(16));

    while offset < frame.len() {
        let len_bytes: [u8; 4] = frame.get(offset..offset + 4)?.try_into().ok()?;
        let nalu_len = u32::from_be_bytes(len_bytes) as usize;
        offset += 4;
        if nalu_len == 0 {
            return None;
        }
        let end = offset.checked_add(nalu_len)?;
        let nalu = frame.get(offset..end)?;
        let &hdr = nalu.first()?;
        if !is_valid_nalu_header(hdr) {
            return None;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nalu);
        offset = end;
        nalu_count += 1;
    }

    (nalu_count > 0 && offset == frame.len()).then(|| Arc::from(out))
}
