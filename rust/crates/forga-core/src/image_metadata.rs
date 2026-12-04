//! Strip photo metadata before storage (Nest `attachments/image-metadata.ts`, L27).
//!
//! JPEG: drop EXIF/XMP/IPTC/comments; keep orientation as a minimal EXIF when needed;
//! keep JFIF (APP0), ICC (APP2) and Adobe (APP14). PNG: drop eXIf/tEXt/iTXt/zTXt/tIME.
//! WebP: drop EXIF/XMP chunks and clear their VP8X flags. Unparseable files stay unchanged.

/// Removes location/camera/time metadata from photos. PDFs and unknown types are returned as-is.
pub fn strip_image_metadata(data: Vec<u8>, content_type: &str) -> Vec<u8> {
    let result = match content_type {
        "image/jpeg" => strip_jpeg(&data),
        "image/png" => strip_png(&data),
        "image/webp" => strip_webp(&data),
        _ => return data,
    };
    result.unwrap_or(data)
}

const ORIENTATION_TAG: u16 = 0x0112;

fn read_u16(buf: &[u8], offset: usize, little: bool) -> Option<u16> {
    let b = buf.get(offset..offset + 2)?;
    Some(if little {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    })
}

fn read_u32(buf: &[u8], offset: usize, little: bool) -> Option<u32> {
    let b = buf.get(offset..offset + 4)?;
    Some(if little {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    })
}

/// EXIF orientation (1–8) from an APP1 segment payload, or `None`.
fn exif_orientation(payload: &[u8]) -> Option<u16> {
    if payload.get(..6)? != b"Exif\0\0" {
        return None;
    }
    let tiff = &payload[6..];
    let little = tiff.get(..2)? == b"II";
    let ifd = read_u32(tiff, 4, little)? as usize;
    let count = read_u16(tiff, ifd, little)? as usize;
    for i in 0..count {
        let entry = ifd + 2 + i * 12;
        if read_u16(tiff, entry, little)? == ORIENTATION_TAG {
            let value = read_u16(tiff, entry + 8, little)?;
            return if (1..=8).contains(&value) {
                Some(value)
            } else {
                None
            };
        }
    }
    None
}

/// APP1 with only the orientation (big-endian TIFF, one IFD entry).
fn orientation_segment(orientation: u16) -> Vec<u8> {
    let mut payload = vec![0u8; 6 + 8 + 2 + 12 + 4];
    payload[..6].copy_from_slice(b"Exif\0\0");
    payload[6..8].copy_from_slice(b"MM");
    payload[8..10].copy_from_slice(&42u16.to_be_bytes());
    payload[10..14].copy_from_slice(&8u32.to_be_bytes());
    payload[14..16].copy_from_slice(&1u16.to_be_bytes());
    payload[16..18].copy_from_slice(&ORIENTATION_TAG.to_be_bytes());
    payload[18..20].copy_from_slice(&3u16.to_be_bytes());
    payload[20..24].copy_from_slice(&1u32.to_be_bytes());
    payload[24..26].copy_from_slice(&orientation.to_be_bytes());
    let mut header = vec![0xff, 0xe1, 0, 0];
    let len = (payload.len() + 2) as u16;
    header[2..4].copy_from_slice(&len.to_be_bytes());
    [header, payload].concat()
}

fn strip_jpeg(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 2 || data[0] != 0xff || data[1] != 0xd8 {
        return None;
    }
    let mut parts: Vec<Vec<u8>> = vec![data[..2].to_vec()];
    let mut orientation: Option<u16> = None;
    let mut offset = 2;
    while offset + 4 <= data.len() {
        if data[offset] != 0xff {
            return None;
        }
        let marker = data[offset + 1];
        if marker == 0xff {
            offset += 1;
            continue;
        }
        // Start of scan: compressed image follows unchanged.
        if marker == 0xda {
            if let Some(o) = orientation.filter(|&o| o != 1) {
                parts.insert(1, orientation_segment(o));
            }
            parts.push(data[offset..].to_vec());
            return Some(parts.concat());
        }
        let length = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        if offset + 2 + length > data.len() {
            return None;
        }
        let segment = &data[offset..offset + 2 + length];
        let is_app = (0xe0..=0xef).contains(&marker);
        let kept_app = marker == 0xe0 || marker == 0xe2 || marker == 0xee;
        if marker == 0xe1 {
            orientation = orientation.or_else(|| exif_orientation(&segment[4..]));
        }
        if !(is_app && !kept_app) && marker != 0xfe {
            parts.push(segment.to_vec());
        }
        offset += 2 + length;
    }
    None
}

const PNG_DROPPED: &[&[u8]] = &[b"eXIf", b"tEXt", b"iTXt", b"zTXt", b"tIME"];

fn strip_png(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 8 || data[..8] != [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a] {
        return None;
    }
    let mut parts: Vec<&[u8]> = vec![&data[..8]];
    let mut offset = 8;
    while offset + 12 <= data.len() {
        let length = u32::from_be_bytes(data[offset..offset + 4].try_into().ok()?) as usize;
        let typ = &data[offset + 4..offset + 8];
        let end = offset + 12 + length;
        if end > data.len() {
            return None;
        }
        if !PNG_DROPPED.iter().any(|t| *t == typ) {
            parts.push(&data[offset..end]);
        }
        offset = end;
        if typ == b"IEND" {
            break;
        }
    }
    Some(parts.concat())
}

fn strip_webp(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut offset = 12;
    while offset + 8 <= data.len() {
        let typ = &data[offset..offset + 4];
        let size = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().ok()?) as usize;
        let padded = size + (size % 2);
        let end = offset + 8 + padded;
        if offset + 8 + size > data.len() {
            return None;
        }
        let mut chunk = data[offset..end.min(data.len())].to_vec();
        if typ == b"VP8X" && chunk.len() > 8 {
            chunk[8] &= !0x0c;
        }
        if typ != b"EXIF" && typ != b"XMP " {
            parts.push(chunk);
        }
        offset = end;
    }
    let body = parts.concat();
    let mut header = data[..12].to_vec();
    let riff_size = (body.len() + 4) as u32;
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Some([header, body].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut header = vec![0xff, marker, 0, 0];
        let len = (payload.len() + 2) as u16;
        header[2..4].copy_from_slice(&len.to_be_bytes());
        [header, payload.to_vec()].concat()
    }

    fn exif(orientation: u16) -> Vec<u8> {
        let mut tiff = vec![0u8; 8 + 2 + 2 * 12 + 4];
        tiff[..2].copy_from_slice(b"II");
        tiff[2..4].copy_from_slice(&42u16.to_le_bytes());
        tiff[4..8].copy_from_slice(&8u32.to_le_bytes());
        tiff[8..10].copy_from_slice(&2u16.to_le_bytes());
        tiff[10..12].copy_from_slice(&0x0112u16.to_le_bytes());
        tiff[12..14].copy_from_slice(&3u16.to_le_bytes());
        tiff[14..18].copy_from_slice(&1u32.to_le_bytes());
        tiff[18..20].copy_from_slice(&orientation.to_le_bytes());
        tiff[22..24].copy_from_slice(&0x8825u16.to_le_bytes());
        tiff[24..26].copy_from_slice(&4u16.to_le_bytes());
        tiff[26..30].copy_from_slice(&1u32.to_le_bytes());
        tiff[30..34].copy_from_slice(&0u32.to_le_bytes());
        [
            b"Exif\0\0".to_vec(),
            tiff,
            b"GPS 48.7758 9.1829 Kamera XY".to_vec(),
        ]
        .concat()
    }

    fn png_chunk(typ: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(typ);
        out.extend_from_slice(data);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out
    }

    fn webp_chunk(typ: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = typ.to_vec();
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    const SCAN: &[u8] = &[0xff, 0xda, 0x00, 0x04, 0x01, 0x02, 0x11, 0x22, 0x33, 0xff, 0xd9];

    fn jpeg(orientation: u16) -> Vec<u8> {
        [
            vec![0xff, 0xd8],
            segment(0xe0, b"JFIF\0\x01\x01"),
            segment(0xe1, &exif(orientation)),
            segment(0xe1, b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta>Ort</x:xmpmeta>"),
            segment(0xed, b"Photoshop 3.0\0IPTC"),
            segment(0xfe, b"Kommentar"),
            segment(0xdb, &[1, 1, 1, 1, 1]),
            SCAN.to_vec(),
        ]
        .concat()
    }

    #[test]
    fn removes_exif_xmp_iptc_comments_keeps_orientation() {
        let stripped = strip_image_metadata(jpeg(6), "image/jpeg");
        let text = String::from_utf8_lossy(&stripped);
        assert!(!text.contains("GPS"));
        assert!(!text.contains("xmpmeta"));
        assert!(!text.contains("IPTC"));
        assert!(!text.contains("Kommentar"));
        assert!(text.contains("JFIF"));
        assert_eq!(&stripped[stripped.len() - SCAN.len()..], SCAN);
        assert!(stripped.windows(2).any(|w| w == [0xff, 0xdb]));
        let app1 = stripped.windows(2).position(|w| w == [0xff, 0xe1]).expect("APP1");
        assert_eq!(&stripped[app1 + 4..app1 + 10], b"Exif\0\0");
        assert_eq!(u16::from_be_bytes([stripped[app1 + 4 + 6 + 8 + 2 + 8], stripped[app1 + 4 + 6 + 8 + 2 + 9]]), 6);
    }

    #[test]
    fn drops_exif_for_upright_photos() {
        let stripped = strip_image_metadata(jpeg(1), "image/jpeg");
        assert!(!stripped.windows(2).any(|w| w == [0xff, 0xe1]));
    }

    #[test]
    fn removes_png_text_and_exif() {
        let png = [
            [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a].to_vec(),
            png_chunk(b"IHDR", &[0; 13]),
            png_chunk(b"tEXt", b"Author\0Max Mustermann"),
            png_chunk(b"eXIf", b"MM GPS"),
            png_chunk(b"IDAT", &[7, 7, 7]),
            png_chunk(b"IEND", &[]),
        ]
        .concat();
        let stripped = strip_image_metadata(png, "image/png");
        let text = String::from_utf8_lossy(&stripped);
        assert!(!text.contains("Mustermann"));
        assert!(!text.contains("eXIf"));
        assert!(text.contains("IDAT"));
        assert!(text.contains("IEND"));
    }

    #[test]
    fn removes_webp_exif_xmp_and_flags() {
        let mut vp8x = vec![0u8; 10];
        vp8x[0] = 0x0c;
        let body = [
            webp_chunk(b"VP8X", &vp8x),
            webp_chunk(b"VP8 ", &[3, 3, 3, 3, 3, 3]),
            webp_chunk(b"EXIF", b"GPS position"),
            webp_chunk(b"XMP ", b"<xmp/>"),
        ]
        .concat();
        let mut header = b"RIFF????WEBP".to_vec();
        header[4..8].copy_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        let stripped = strip_image_metadata([header, body].concat(), "image/webp");
        let text = String::from_utf8_lossy(&stripped);
        assert!(!text.contains("GPS"));
        assert!(!text.to_ascii_lowercase().contains("xmp"));
        assert_eq!(u32::from_le_bytes(stripped[4..8].try_into().unwrap()), (stripped.len() - 8) as u32);
        assert_eq!(stripped[20] & 0x0c, 0);
    }

    #[test]
    fn leaves_pdf_and_damaged_unchanged() {
        let pdf = b"%PDF-1.4 Author".to_vec();
        assert_eq!(strip_image_metadata(pdf.clone(), "application/pdf"), pdf);
        let broken = vec![0xff, 0xd8, 0x00, 0x01];
        assert_eq!(strip_image_metadata(broken.clone(), "image/jpeg"), broken);
    }
}
