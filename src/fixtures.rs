use std::path::{Path, PathBuf};

use crate::decode::decode;
use crate::meta::Metadata;

pub fn sample(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join(name)
}

pub fn noise() -> impl FnMut() -> u8 {
    let mut state = 5u32;
    move || {
        state = state.wrapping_mul(1103515245).wrapping_add(12345) & 0x7fff_ffff;
        (state >> 16) as u8
    }
}

pub fn gradient(width: u32, height: u32, alpha: u8) -> Vec<u8> {
    (0..width * height)
        .flat_map(|i| {
            let (x, y) = (i % width, i / width);
            [
                (x * 255 / width) as u8,
                (y * 255 / height) as u8,
                (x + y) as u8,
                alpha,
            ]
        })
        .collect()
}

/// Little-endian TIFF with nothing but Orientation=6, 90° clockwise
pub const ROTATED_TIFF: &[u8] = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";

pub const ROTATED_XMP: &[u8] = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:tiff="http://ns.adobe.com/tiff/1.0/" tiff:Orientation="6"/></rdf:RDF></x:xmpmeta>"#;

pub fn rotated_metadata() -> Metadata {
    Metadata {
        icc: None,
        exif: Some(ROTATED_TIFF.to_vec()),
        xmp: Some(ROTATED_XMP.to_vec()),
    }
}

/// Expects an 8×4 image with [`rotated_metadata`], which decodes as 4×8 if its EXIF was written
pub fn assert_has_rotated_metadata(encoded: &[u8]) {
    let out = decode(encoded, 1).unwrap();
    assert_eq!((out.width, out.height), (4, 8));
    assert!(out.meta.exif.is_some());
    assert!(out.meta.xmp.is_some());
}
