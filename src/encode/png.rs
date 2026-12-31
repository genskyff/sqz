use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Mutex;

use anyhow::{Result, anyhow};
use flate2::Compression;
use flate2::write::ZlibEncoder;
use rayon::prelude::*;

use super::{icc_matches, is_gray, is_opaque};
use crate::meta::Metadata;

/// A search only estimates lossy sizes, but finalizes lossless ones unless they exceed `cap`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    Search { cap: u64 },
    Final,
}

/// Lower levels rank filters differently from the best level and pick the wrong one
const PROBE_LEVEL: u8 = 6;
const BEST_LEVEL: u8 = 9;

/// From this compression ratio on, the best level is always worth a try
const COMPRESSIBLE_RATIO: usize = 16;

/// Below that ratio, skip the best level if the trial exceeds the limit by this factor
const HOPELESS_MARGIN: f64 = 1.3;

/// Fails beyond `limit` bytes to stop the compressor early
struct Capped {
    out: Vec<u8>,
    limit: usize,
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.out.len() + buf.len() > self.limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn zlib_within(
    level: u8,
    limit: usize,
    write: impl FnOnce(&mut ZlibEncoder<Capped>) -> io::Result<()>,
) -> Option<Vec<u8>> {
    let sink = Capped {
        out: Vec::new(),
        limit,
    };
    let mut encoder = ZlibEncoder::new(sink, Compression::new(u32::from(level)));
    write(&mut encoder).ok()?;
    Some(encoder.finish().ok()?.out)
}

fn zlib(data: &[u8], level: u8) -> Vec<u8> {
    zlib_within(level, usize::MAX, |w| w.write_all(data))
        .expect("nothing stops an unlimited encoder")
}

const COLOR_GRAY: u8 = 0;
const COLOR_RGB: u8 = 2;
const COLOR_INDEXED: u8 = 3;
const COLOR_GRAY_ALPHA: u8 = 4;
const COLOR_RGBA: u8 = 6;

/// Filtered rows of a search step, kept so that finalizing only has to recompress them
struct Probe {
    quality: u8,
    filtered: Vec<u8>,
    header_len: usize,
    idat_len: usize,
}

impl Probe {
    fn refine(self, mut png: Vec<u8>) -> Vec<u8> {
        if let Some(idat) = zlib_within(BEST_LEVEL, self.idat_len - 1, |w| {
            w.write_all(&self.filtered)
        }) {
            png.truncate(self.header_len);
            finish(&mut png, &idat);
        }
        png
    }
}

#[derive(Default)]
struct Probes {
    best: Option<Probe>,
    over: Vec<(Probe, Vec<u8>)>,
}

impl Probes {
    fn record(&mut self, probe: Probe, png: &[u8], cap: u64) {
        if png.len() as u64 <= cap {
            if self.best.as_ref().is_none_or(|p| probe.quality > p.quality) {
                self.best = Some(probe);
            }
            return;
        }
        // Climbing starts at the lowest quality over the cap, retesting at the highest
        let i = self
            .over
            .partition_point(|(p, _)| p.quality < probe.quality);
        if self.over.len() == 2 && i == 1 {
            return;
        }
        self.over.insert(i, (probe, png.to_vec()));
        if self.over.len() > 2 {
            self.over.remove(1);
        }
    }

    fn take_over(&mut self, quality: u8) -> Option<(Probe, Vec<u8>)> {
        let i = self.over.iter().position(|(p, _)| p.quality == quality)?;
        Some(self.over.remove(i))
    }
}

pub struct PngJob<'a> {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    probes: Mutex<Probes>,
    meta: Metadata<'a>,
    max_colors: u32,
    dither: f32,
}

impl<'a> PngJob<'a> {
    pub fn new(
        width: u32,
        height: u32,
        mut rgba: Vec<u8>,
        max_colors: u32,
        dither: f32,
        meta: Metadata<'a>,
    ) -> Self {
        // The RGB of fully transparent pixels is invisible and compresses best as zeros
        for p in rgba.as_chunks_mut::<4>().0 {
            if p[3] == 0 {
                p[..3].fill(0);
            }
        }
        Self {
            width,
            height,
            rgba,
            probes: Mutex::default(),
            meta,
            max_colors,
            dither,
        }
    }

    pub fn dither(&self) -> f32 {
        self.dither
    }

    pub fn disable_dither(&mut self) {
        self.dither = 0.0;
        *self.probes.get_mut().unwrap() = Probes::default();
    }

    pub fn encode(&self, quality: u8, effort: Effort) -> Result<Vec<u8>> {
        if quality >= 100 {
            return Ok(self.lossless(effort));
        }
        if effort == Effort::Final {
            let cached = self.probes.lock().unwrap().take_over(quality);
            if let Some((probe, png)) = cached {
                return Ok(probe.refine(png));
            }
        }
        let raster = self.quantize(quality)?;
        let (filtered, idat) = compress(&raster, (effort == Effort::Final).then_some(usize::MAX));
        let mut png = header(&raster, self.width, self.height, idat.len(), self.meta);
        let header_len = png.len();
        finish(&mut png, &idat);
        if let Effort::Search { cap } = effort {
            let probe = Probe {
                quality,
                filtered,
                header_len,
                idat_len: idat.len(),
            };
            self.probes.lock().unwrap().record(probe, &png, cap);
        }
        Ok(png)
    }

    pub fn refine(&self, quality: u8, searched: Vec<u8>) -> Result<Vec<u8>> {
        let probe = self.probes.lock().unwrap().best.take();
        if let Some(p) = probe.filter(|p| p.quality == quality) {
            return Ok(p.refine(searched));
        }
        // Sizes are not monotonic, so the cached quality may be above the one found
        let refined = self.encode(quality, Effort::Final)?;
        Ok(if refined.len() < searched.len() {
            refined
        } else {
            searched
        })
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn quantize(&self, quality: u8) -> Result<Raster> {
        let pixels = bytemuck::cast_slice(&self.rgba);
        let quant_err = |e: imagequant::Error| anyhow!("cannot quantize PNG: {e}");
        let mut attr = imagequant::new();
        attr.set_max_colors(self.max_colors).map_err(quant_err)?;
        attr.set_quality(0, quality).map_err(quant_err)?;
        let mut image = attr
            .new_image_borrowed(pixels, self.width as usize, self.height as usize, 0.0)
            .map_err(quant_err)?;
        let mut result = attr.quantize(&mut image).map_err(quant_err)?;
        result.set_dithering_level(self.dither).map_err(quant_err)?;
        let (palette, indices) = result.remapped(&mut image).map_err(quant_err)?;
        Ok(Raster::indexed(
            bytemuck::cast_slice(&palette),
            indices,
            self.width,
        ))
    }

    fn lossless(&self, effort: Effort) -> Vec<u8> {
        let opaque = is_opaque(&self.rgba);
        let gray =
            self.meta.icc.is_none_or(|icc| icc_matches(icc, true)) && is_gray::<4>(&self.rgba);

        let mut candidates = vec![Raster::truecolor(&self.rgba, self.width, gray, opaque)];
        if let Some((palette, indices)) = exact_palette(&self.rgba) {
            candidates.push(Raster::indexed(&palette, indices, self.width));
        }
        let best_within = match effort {
            Effort::Search { cap } => usize::try_from(cap).unwrap_or(usize::MAX),
            Effort::Final => usize::MAX,
        };
        let (raster, idat) = candidates
            .into_par_iter()
            .map(|r| {
                let (_, idat) = compress(&r, Some(best_within));
                (r, idat)
            })
            .min_by_key(|(_, idat)| idat.len())
            .expect("there is at least one candidate");
        let mut png = header(&raster, self.width, self.height, idat.len(), self.meta);
        finish(&mut png, &idat);
        png
    }
}

struct Raster {
    color_type: u8,
    bit_depth: u8,
    /// Bytes to the left neighbor when filtering, at least 1
    filter_bpp: usize,
    row_bytes: usize,
    rows: Vec<u8>,
    plte: Vec<u8>,
    trns: Vec<u8>,
}

impl Raster {
    fn truecolor(rgba: &[u8], width: u32, gray: bool, opaque: bool) -> Self {
        let pixels = rgba.as_chunks::<4>().0;
        let (color_type, filter_bpp, rows) = match (gray, opaque) {
            (true, true) => (COLOR_GRAY, 1, pixels.iter().map(|p| p[0]).collect()),
            (true, false) => (
                COLOR_GRAY_ALPHA,
                2,
                pixels
                    .iter()
                    .map(|p| [p[0], p[3]])
                    .collect::<Vec<_>>()
                    .into_flattened(),
            ),
            (false, true) => (
                COLOR_RGB,
                3,
                pixels
                    .iter()
                    .map(|p| [p[0], p[1], p[2]])
                    .collect::<Vec<_>>()
                    .into_flattened(),
            ),
            (false, false) => (COLOR_RGBA, 4, rgba.to_vec()),
        };
        Self {
            color_type,
            bit_depth: 8,
            filter_bpp,
            row_bytes: width as usize * filter_bpp,
            rows,
            plte: Vec::new(),
            trns: Vec::new(),
        }
    }

    /// Translucent colors go first so that tRNS can stop early
    fn indexed(palette: &[[u8; 4]], mut indices: Vec<u8>, width: u32) -> Self {
        let mut used = [false; 256];
        for &i in &indices {
            used[usize::from(i)] = true;
        }
        let mut order: Vec<usize> = (0..palette.len()).filter(|&i| used[i]).collect();
        order.sort_by_key(|&i| palette[i][3] == 255);
        let mut remap = [0u8; 256];
        for (new, &old) in order.iter().enumerate() {
            remap[old] = new as u8;
        }

        let bit_depth: u8 = match order.len() {
            0..=2 => 1,
            3..=4 => 2,
            5..=16 => 4,
            _ => 8,
        };
        let width = width as usize;
        let depth = usize::from(bit_depth);
        let row_bytes = (width * depth).div_ceil(8);
        let rows = if bit_depth == 8 {
            if order.iter().copied().ne(0..order.len()) {
                for i in &mut indices {
                    *i = remap[usize::from(*i)];
                }
            }
            indices
        } else {
            let mut rows = vec![0u8; row_bytes * (indices.len() / width)];
            for (row_in, row_out) in indices
                .chunks_exact(width)
                .zip(rows.chunks_exact_mut(row_bytes))
            {
                for (x, &i) in row_in.iter().enumerate() {
                    let bit = x * depth;
                    row_out[bit / 8] |= remap[usize::from(i)] << (8 - depth - bit % 8);
                }
            }
            rows
        };

        let plte = order
            .iter()
            .flat_map(|&i| &palette[i][..3])
            .copied()
            .collect();
        let trns = order
            .iter()
            .map(|&i| palette[i][3])
            .take_while(|&a| a != 255)
            .collect();
        Self {
            color_type: COLOR_INDEXED,
            bit_depth,
            filter_bpp: 1,
            row_bytes,
            rows,
            plte,
            trns,
        }
    }
}

fn exact_palette(rgba: &[u8]) -> Option<(Vec<[u8; 4]>, Vec<u8>)> {
    let mut lookup: HashMap<[u8; 4], u8> = HashMap::new();
    let mut palette = Vec::new();
    let mut indices = Vec::with_capacity(rgba.len() / 4);
    let mut last: Option<([u8; 4], u8)> = None;
    for &color in rgba.as_chunks::<4>().0 {
        let index = match last {
            Some((c, i)) if c == color => i,
            _ => match lookup.get(&color) {
                Some(&i) => i,
                None => {
                    if palette.len() == 256 {
                        return None;
                    }
                    let i = palette.len() as u8;
                    lookup.insert(color, i);
                    palette.push(color);
                    i
                }
            },
        };
        last = Some((color, index));
        indices.push(index);
    }
    Some((palette, indices))
}

#[derive(Debug, Clone, Copy)]
enum Filter {
    Fixed(u8),
    /// The filter with the smallest sum of absolute values in each row
    MinSum,
}

const ALL_FILTERS: [Filter; 6] = [
    Filter::Fixed(0),
    Filter::Fixed(1),
    Filter::Fixed(2),
    Filter::Fixed(3),
    Filter::Fixed(4),
    Filter::MinSum,
];
const INDEXED_FILTERS: [Filter; 2] = [Filter::Fixed(0), Filter::MinSum];

/// The filtered rows that compress best and their IDAT
#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn compress(raster: &Raster, refine_limit: Option<usize>) -> (Vec<u8>, Vec<u8>) {
    let filters: &[Filter] = if raster.color_type == COLOR_INDEXED || raster.bit_depth < 8 {
        &INDEXED_FILTERS
    } else {
        &ALL_FILTERS
    };
    let buffered = |filter| {
        let mut out = Vec::with_capacity(raster.rows.len() + raster.rows.len() / raster.row_bytes);
        apply_filter(raster, filter, &mut out).expect("writing to a Vec cannot fail");
        out
    };
    // Indexed images are usually smallest unfiltered, so start the best level on that early
    let speculate = raster.color_type == COLOR_INDEXED
        && refine_limit == Some(usize::MAX)
        && rayon::current_num_threads() >= 3;
    let (filter, filtered, trial, best) = filters
        .par_iter()
        .map(|&f| {
            // Fixed filters are cheap to repeat; MinSum is not, so keep its rows
            if raster.color_type != COLOR_INDEXED && matches!(f, Filter::Fixed(_)) {
                let trial = zlib_within(PROBE_LEVEL, usize::MAX, |w| apply_filter(raster, f, w))
                    .expect("nothing stops an unlimited encoder");
                (f, None, trial, None)
            } else {
                let filtered = buffered(f);
                let probe = || zlib(&filtered, PROBE_LEVEL);
                let (trial, best) = if speculate && matches!(f, Filter::Fixed(0)) {
                    rayon::join(probe, || Some(zlib(&filtered, BEST_LEVEL)))
                } else {
                    (probe(), None)
                };
                (f, Some(filtered), trial, best)
            }
        })
        .min_by_key(|(_, _, z, _)| z.len())
        .expect("there is at least one filter");
    let filtered = filtered.unwrap_or_else(|| buffered(filter));
    let idat = match (refine_limit, best) {
        (_, Some(best)) if best.len() < trial.len() => best,
        (Some(limit), None) => refine_idat(&filtered, trial, limit, raster.rows.len()),
        _ => trial,
    };
    (filtered, idat)
}

fn refine_idat(filtered: &[u8], trial: Vec<u8>, limit: usize, raw_len: usize) -> Vec<u8> {
    let compressible = trial.len() * COMPRESSIBLE_RATIO <= raw_len;
    if !compressible && trial.len() as f64 > limit as f64 * HOPELESS_MARGIN {
        return trial;
    }
    let limit = limit.min(trial.len() - 1);
    zlib_within(BEST_LEVEL, limit, |w| w.write_all(filtered)).unwrap_or(trial)
}

fn apply_filter(raster: &Raster, filter: Filter, out: &mut impl Write) -> io::Result<()> {
    let rb = raster.row_bytes;
    let bpp = raster.filter_bpp;
    let height = raster.rows.len() / rb;
    let zero = vec![0u8; rb];
    let mut scratch = vec![0u8; rb + 1];
    let mut best = vec![0u8; rb + 1];
    for y in 0..height {
        let row = &raster.rows[y * rb..(y + 1) * rb];
        let prev = if y == 0 {
            &zero[..]
        } else {
            &raster.rows[(y - 1) * rb..y * rb]
        };
        match filter {
            Filter::Fixed(t) => {
                scratch[0] = t;
                filter_row(t, row, prev, bpp, &mut scratch[1..]);
                out.write_all(&scratch)?;
            }
            Filter::MinSum => {
                let mut best_score = u64::MAX;
                for t in 0..5 {
                    filter_row(t, row, prev, bpp, &mut scratch[1..]);
                    let score = scratch[1..]
                        .iter()
                        .map(|&b| u64::from((b as i8).unsigned_abs()))
                        .sum();
                    if score < best_score {
                        best_score = score;
                        scratch[0] = t;
                        std::mem::swap(&mut best, &mut scratch);
                    }
                }
                out.write_all(&best)?;
            }
        }
    }
    Ok(())
}

fn filter_row(t: u8, row: &[u8], prev: &[u8], bpp: usize, out: &mut [u8]) {
    // The first bpp bytes have no left neighbor; without that branch the main loop vectorizes
    for i in 0..bpp {
        let predicted = match t {
            0 | 1 => 0,
            3 => prev[i] / 2,
            _ => prev[i],
        };
        out[i] = row[i].wrapping_sub(predicted);
    }
    // row and prev from their start are the left and upper left neighbors
    let body = out[bpp..]
        .iter_mut()
        .zip(&row[bpp..])
        .zip(&prev[bpp..])
        .zip(row)
        .zip(prev);
    match t {
        0 => body.for_each(|((((o, &x), _), _), _)| *o = x),
        1 => body.for_each(|((((o, &x), _), &left), _)| *o = x.wrapping_sub(left)),
        2 => body.for_each(|((((o, &x), &up), _), _)| *o = x.wrapping_sub(up)),
        3 => body.for_each(|((((o, &x), &up), &left), _)| {
            *o = x.wrapping_sub(((u16::from(left) + u16::from(up)) / 2) as u8)
        }),
        _ => body.for_each(|((((o, &x), &up), &left), &upper_left)| {
            *o = x.wrapping_sub(paeth(left, up, upper_left))
        }),
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let pa = (p - i16::from(a)).abs();
    let pb = (p - i16::from(b)).abs();
    let pc = (p - i16::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn header(raster: &Raster, width: u32, height: u32, idat_len: usize, meta: Metadata) -> Vec<u8> {
    let mut out = Vec::with_capacity(idat_len + raster.plte.len() + 1024);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    // Bit depth, color type, compression, filter, interlace
    ihdr.extend_from_slice(&[raster.bit_depth, raster.color_type, 0, 0, 0]);
    write_chunk(&mut out, b"IHDR", &ihdr);

    let gray = matches!(raster.color_type, COLOR_GRAY | COLOR_GRAY_ALPHA);
    if let Some(icc) = meta.icc.filter(|icc| icc_matches(icc, gray)) {
        // Profile name, NUL, compression method
        let mut iccp = b"ICC Profile\0\0".to_vec();
        iccp.extend_from_slice(&zlib(icc, BEST_LEVEL));
        write_chunk(&mut out, b"iCCP", &iccp);
    }
    if let Some(exif) = meta.exif {
        write_chunk(&mut out, b"eXIf", exif);
    }
    if let Some(xmp) = meta.xmp {
        // Keyword, NUL, no compression as XMP requires, method, empty language tag and translation
        let mut itxt = b"XML:com.adobe.xmp\0\0\0\0\0".to_vec();
        itxt.extend_from_slice(xmp);
        write_chunk(&mut out, b"iTXt", &itxt);
    }
    if !raster.plte.is_empty() {
        write_chunk(&mut out, b"PLTE", &raster.plte);
    }
    if !raster.trns.is_empty() {
        write_chunk(&mut out, b"tRNS", &raster.trns);
    }
    out
}

fn finish(out: &mut Vec<u8>, idat: &[u8]) {
    write_chunk(out, b"IDAT", idat);
    write_chunk(out, b"IEND", &[]);
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = crc32fast::Hasher::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&crc.finalize().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode;
    use crate::meta::{ROTATED_TIFF, ROTATED_XMP};

    fn gradient(width: u32, height: u32) -> Vec<u8> {
        (0..width * height)
            .flat_map(|i| {
                let (x, y) = (i % width, i / width);
                [
                    (x * 255 / width) as u8,
                    (y * 255 / height) as u8,
                    ((x + y) % 256) as u8,
                    255,
                ]
            })
            .collect()
    }

    #[test]
    fn lossless_roundtrip_truecolor() {
        for (gray, alpha) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut src = gradient(37, 23);
            for [r, g, b, a] in src.as_chunks_mut::<4>().0 {
                if alpha {
                    *a = (*g).max(1);
                }
                if gray {
                    *g = *r;
                    *b = *r;
                }
            }
            let job = PngJob::new(37, 23, src.clone(), 256, 1.0, Metadata::default());
            for effort in [Effort::Search { cap: u64::MAX }, Effort::Final] {
                let png = job.encode(100, effort).unwrap();
                assert_eq!(decode(&png, 1).unwrap().pixels.into_rgba(), src);
            }
        }
    }

    #[test]
    fn lossless_roundtrip_palette_with_alpha() {
        // A 2-bit palette whose rows end in padding
        let colors = [[255, 0, 0, 255], [0, 0, 255, 128], [0, 0, 0, 0]];
        let src: Vec<u8> = (0..13 * 5).flat_map(|i| colors[i % 3]).collect();
        let png = PngJob::new(13, 5, src.clone(), 256, 1.0, Metadata::default())
            .encode(100, Effort::Final)
            .unwrap();
        assert_eq!(decode(&png, 1).unwrap().pixels.into_rgba(), src);
    }

    #[test]
    fn indexed_remaps_eight_bit_indices_after_palette_reordering() {
        let mut palette: Vec<_> = (0..19).map(|i| [i, 0, 0, 255]).collect();
        palette[17][3] = 128;
        let raster = Raster::indexed(&palette, (1..19).collect(), 9);
        assert_eq!(raster.trns, [128]);
        for (i, &index) in raster.rows.iter().enumerate() {
            assert_eq!(raster.plte[usize::from(index) * 3], palette[i + 1][0]);
        }
    }

    /// Tiled random blocks, over 40% larger at the trial level than at the best level
    fn tiles(width: u32, height: u32) -> Vec<u8> {
        let mut state = 5u32;
        let tile: Vec<u8> = (0..16 * 16)
            .map(|_| {
                state = state.wrapping_mul(1103515245).wrapping_add(12345) & 0x7fff_ffff;
                ((state >> 16) % 8) as u8 * 36
            })
            .collect();
        (0..width * height)
            .flat_map(|i| {
                let v = tile[((i / width % 16) * 16 + i % width % 16) as usize];
                [v, 255 - v, v / 2, 255]
            })
            .collect()
    }

    #[test]
    fn lossless_search_settles_within_cap() {
        let job = PngJob::new(480, 360, tiles(480, 360), 256, 1.0, Metadata::default());
        let best = job.encode(100, Effort::Final).unwrap();
        // A cap of 0 yields the trial, too large for HOPELESS_MARGIN to let the checks below pass
        let estimate = job.encode(100, Effort::Search { cap: 0 }).unwrap();
        assert!(estimate.len() as f64 > best.len() as f64 * HOPELESS_MARGIN);

        let cap = best.len() as u64;
        assert_eq!(job.encode(100, Effort::Search { cap }).unwrap(), best);
        let over = job.encode(100, Effort::Search { cap: cap - 1 }).unwrap();
        assert!(over.len() as u64 > cap - 1);
    }

    #[test]
    fn lossy_respects_max_colors() {
        let src = gradient(64, 64);
        let png = PngJob::new(64, 64, src, 16, 0.0, Metadata::default())
            .encode(80, Effort::Final)
            .unwrap();
        let rgba = decode(&png, 1).unwrap().pixels.into_rgba();
        let distinct: std::collections::HashSet<_> = rgba.as_chunks::<4>().0.iter().collect();
        assert!(distinct.len() <= 16);
    }

    #[test]
    fn refine_keeps_the_winning_filter_when_a_lower_quality_finishes_last() {
        let src = gradient(128, 96);
        let job = PngJob::new(128, 96, src, 256, 1.0, Metadata::default());
        let probe = Effort::Search { cap: u64::MAX };
        let winner = job.encode(80, probe).unwrap();
        job.encode(30, probe).unwrap();
        assert_eq!(
            job.probes.lock().unwrap().best.as_ref().unwrap().quality,
            80
        );
        let refined = job.refine(80, winner).unwrap();
        assert_eq!(refined, job.encode(80, Effort::Final).unwrap());
        decode(&refined, 1).unwrap();
    }

    #[test]
    fn over_limit_probes_reuse_both_ends_regardless_of_order() {
        let job = PngJob::new(64, 48, gradient(64, 48), 256, 1.0, Metadata::default());
        for q in [70, 80, 60, 99, 75] {
            job.encode(q, Effort::Search { cap: 0 }).unwrap();
        }
        assert_eq!(job.probes.lock().unwrap().over.len(), 2);
        for q in [60, 99] {
            let cached = job.encode(q, Effort::Final).unwrap();
            assert_eq!(cached, job.encode(q, Effort::Final).unwrap());
        }
        assert!(job.probes.lock().unwrap().over.is_empty());
    }

    #[test]
    fn dither_off_recomputes_quantization() {
        let src = gradient(64, 64);
        let mut job = PngJob::new(64, 64, src.clone(), 256, 1.0, Metadata::default());
        let probe = Effort::Search { cap: u64::MAX };
        job.encode(50, probe).unwrap();
        job.encode(60, Effort::Search { cap: 0 }).unwrap();
        job.disable_dither();
        assert!(job.probes.lock().unwrap().over.is_empty());
        let searched = job.encode(50, probe).unwrap();
        let after = job.refine(50, searched).unwrap();
        let fresh = PngJob::new(64, 64, src, 256, 0.0, Metadata::default())
            .encode(50, Effort::Final)
            .unwrap();
        assert_eq!(after, fresh);
    }

    #[test]
    fn writes_metadata() {
        let meta = Metadata {
            icc: None,
            exif: Some(ROTATED_TIFF),
            xmp: Some(ROTATED_XMP),
        };
        let job = PngJob::new(8, 4, gradient(8, 4), 256, 1.0, meta);
        for quality in [100, 50] {
            // Reading it back rotates it, so EXIF was written
            let out = decode(&job.encode(quality, Effort::Final).unwrap(), 1).unwrap();
            assert_eq!((out.width, out.height), (4, 8));
            assert!(out.exif.is_some());
            assert!(out.xmp.is_some());
        }
    }
}
