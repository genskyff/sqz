use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, anyhow};
use flate2::Compression;
use flate2::write::ZlibEncoder;
use rayon::prelude::*;

use super::{icc_matches, is_gray, is_opaque};
use crate::decode::map_pixels;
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

/// Fails beyond `limit` bytes, which can drop at any time, to stop the compressor early
struct Capped<'a> {
    out: Vec<u8>,
    limit: &'a AtomicUsize,
}

impl Write for Capped<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.out.len() + buf.len() > self.limit.load(Ordering::Relaxed) {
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
    limit: &AtomicUsize,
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

fn zlib(level: u8, write: impl FnOnce(&mut ZlibEncoder<Capped>) -> io::Result<()>) -> Vec<u8> {
    zlib_within(level, &AtomicUsize::new(usize::MAX), write)
        .expect("nothing stops an unlimited encoder")
}

const COLOR_GRAY: u8 = 0;
const COLOR_RGB: u8 = 2;
const COLOR_INDEXED: u8 = 3;
const COLOR_GRAY_ALPHA: u8 = 4;
const COLOR_RGBA: u8 = 6;

/// A search step, kept so that finalizing only has to recompress its filtered rows
struct Probe {
    quality: u8,
    filtered: Vec<u8>,
    head: Vec<u8>,
    idat: Vec<u8>,
}

impl Probe {
    fn finalize(self) -> Vec<u8> {
        let (rows, idat) = (&self.filtered, self.idat);
        assemble(&self.head, &refine_idat(rows, idat, usize::MAX, rows.len()))
    }
}

#[derive(Default)]
struct Probes {
    /// The highest quality within the cap
    best: Option<Probe>,
    /// The lowest quality over the cap, where climbing starts, and the highest, where retesting does
    over: Vec<Probe>,
}

impl Probes {
    fn record(&mut self, probe: Probe, fits: bool) {
        if !fits {
            self.over.push(probe);
            self.over.sort_by_key(|p| p.quality);
            if self.over.len() > 2 {
                self.over.remove(1);
            }
        } else if self.best.as_ref().is_none_or(|p| probe.quality > p.quality) {
            self.best = Some(probe);
        }
    }

    fn take(&mut self, quality: u8) -> Option<Probe> {
        match self.over.iter().position(|p| p.quality == quality) {
            Some(i) => Some(self.over.remove(i)),
            None => self.best.take_if(|p| p.quality == quality),
        }
    }
}

pub struct PngJob {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    probes: Mutex<Probes>,
    meta: Metadata,
    max_colors: u32,
    dither: f32,
}

impl PngJob {
    pub fn new(
        width: u32,
        height: u32,
        mut rgba: Vec<u8>,
        max_colors: u32,
        dither: f32,
        meta: Metadata,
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
            return Ok(self.lossless((&self.rgba).into(), effort));
        }
        if effort == Effort::Final {
            // Taken in a statement of its own, so that the lock is free while compressing
            let probe = self.probes.lock().unwrap().take(quality);
            if let Some(probe) = probe {
                return Ok(probe.finalize());
            }
        }
        let raster = self.quantize(quality)?;
        let (filtered, idat) = compress(&raster, (effort == Effort::Final).then_some(usize::MAX));
        let head = self.head(&raster);
        let png = assemble(&head, &idat);
        if let Effort::Search { cap } = effort {
            let probe = Probe {
                quality,
                filtered,
                head,
                idat,
            };
            let fits = png.len() as u64 <= cap;
            self.probes.lock().unwrap().record(probe, fits);
        }
        Ok(png)
    }

    pub fn encode_once(&mut self, quality: u8) -> Result<Vec<u8>> {
        if quality < 100 {
            return self.encode(quality, Effort::Final);
        }
        let rgba = std::mem::take(&mut self.rgba);
        Ok(self.lossless(rgba.into(), Effort::Final))
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn quantize(&self, quality: u8) -> Result<Raster<'_>> {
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

    fn lossless(&self, rgba: Cow<[u8]>, effort: Effort) -> Vec<u8> {
        let opaque = is_opaque(&rgba);
        let icc = self.meta.icc.as_ref();
        let gray = icc.is_none_or(|p| icc_matches(p, true)) && is_gray::<4>(&rgba);

        let exact = exact_palette(&rgba);
        let mut candidates = vec![Raster::truecolor(rgba, self.width, gray, opaque)];
        if let Some((palette, indices)) = exact {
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
        assemble(&self.head(&raster), &idat)
    }

    fn head(&self, raster: &Raster) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let (width, height) = (self.width.to_be_bytes(), self.height.to_be_bytes());
        // Bit depth, color type, compression, filter, interlace
        let format = [raster.bit_depth, raster.color_type, 0, 0, 0];
        write_chunk(&mut out, b"IHDR", &[&width, &height, &format]);

        let gray = matches!(raster.color_type, COLOR_GRAY | COLOR_GRAY_ALPHA);
        if let Some(icc) = self.meta.icc.as_ref().filter(|p| icc_matches(p, gray)) {
            let icc = zlib(BEST_LEVEL, |w| w.write_all(icc));
            // Profile name, NUL, compression method
            write_chunk(&mut out, b"iCCP", &[b"ICC Profile\0\0", &icc]);
        }
        if let Some(exif) = &self.meta.exif {
            write_chunk(&mut out, b"eXIf", &[exif]);
        }
        if let Some(xmp) = &self.meta.xmp {
            // Keyword, NUL, no compression as XMP requires, method, empty language tag and translated keyword
            write_chunk(&mut out, b"iTXt", &[b"XML:com.adobe.xmp\0\0\0\0\0", xmp]);
        }
        if !raster.plte.is_empty() {
            write_chunk(&mut out, b"PLTE", &[&raster.plte]);
        }
        if !raster.trns.is_empty() {
            write_chunk(&mut out, b"tRNS", &[&raster.trns]);
        }
        out
    }
}

struct Raster<'a> {
    color_type: u8,
    bit_depth: u8,
    /// Bytes to the left neighbor when filtering, at least 1
    filter_bpp: usize,
    row_bytes: usize,
    rows: Cow<'a, [u8]>,
    plte: Vec<u8>,
    trns: Vec<u8>,
}

impl<'a> Raster<'a> {
    fn height(&self) -> usize {
        self.rows.len() / self.row_bytes
    }

    fn truecolor(rgba: Cow<'a, [u8]>, width: u32, gray: bool, opaque: bool) -> Self {
        let (color_type, filter_bpp, rows) = match (gray, opaque) {
            (true, true) => (COLOR_GRAY, 1, map_pixels(&rgba, |[v, _, _, _]| [v]).into()),
            (true, false) => (
                COLOR_GRAY_ALPHA,
                2,
                map_pixels(&rgba, |[v, _, _, a]| [v, a]).into(),
            ),
            (false, true) => (
                COLOR_RGB,
                3,
                map_pixels(&rgba, |[r, g, b, _]| [r, g, b]).into(),
            ),
            (false, false) => (COLOR_RGBA, 4, rgba),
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
            rows: rows.into(),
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
            _ => *lookup.entry(color).or_insert_with(|| {
                palette.push(color);
                (palette.len() - 1) as u8
            }),
        };
        if palette.len() > 256 {
            return None;
        }
        last = Some((color, index));
        indices.push(index);
    }
    Some((palette, indices))
}

#[derive(Debug, Clone, Copy, PartialEq)]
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

/// The filtered rows that compress best and their IDAT, at the best level if that fits `refine_limit`
#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn compress(raster: &Raster, refine_limit: Option<usize>) -> (Vec<u8>, Vec<u8>) {
    let indexed = raster.color_type == COLOR_INDEXED;
    let (filters, favorite): (&[Filter], _) = if indexed {
        (&INDEXED_FILTERS, Filter::Fixed(0))
    } else {
        (&ALL_FILTERS, Filter::MinSum)
    };
    let favored = filter_rows(raster, favorite);
    let trial = |&filter: &Filter| {
        let idat = if filter == favorite {
            zlib(PROBE_LEVEL, |w| w.write_all(&favored))
        } else if indexed {
            zlib(PROBE_LEVEL, |w| w.write_all(&filter_rows(raster, filter)))
        } else {
            // Buffering the rows of all six filters would take several times the image
            zlib(PROBE_LEVEL, |w| stream_rows(raster, filter, w))
        };
        (filter, idat)
    };

    // The best level starts on the favorite during the trials and stops if another filter wins
    let limit = AtomicUsize::new(usize::MAX);
    let trials = || {
        let (filter, idat) = filters
            .par_iter()
            .map(trial)
            .min_by_key(|(_, idat)| idat.len())
            .expect("there is at least one filter");
        let useful = if filter == favorite {
            idat.len() - 1
        } else {
            0
        };
        limit.store(useful, Ordering::Relaxed);
        (filter, idat)
    };
    let early = || zlib_within(BEST_LEVEL, &limit, |w| w.write_all(&favored));
    let speculate =
        refine_limit == Some(usize::MAX) && rayon::current_num_threads() > filters.len();
    let ((filter, trial), best) = if speculate {
        rayon::join(trials, early)
    } else {
        (trials(), None)
    };

    if speculate && filter == favorite {
        let idat = best.filter(|b| b.len() < trial.len()).unwrap_or(trial);
        return (favored, idat);
    }
    let filtered = if filter == favorite {
        favored
    } else {
        filter_rows(raster, filter)
    };
    let idat = match refine_limit {
        Some(limit) => refine_idat(&filtered, trial, limit, raster.rows.len()),
        None => trial,
    };
    (filtered, idat)
}

fn refine_idat(filtered: &[u8], trial: Vec<u8>, limit: usize, raw_len: usize) -> Vec<u8> {
    let compressible = trial.len() * COMPRESSIBLE_RATIO <= raw_len;
    if !compressible && trial.len() as f64 > limit as f64 * HOPELESS_MARGIN {
        return trial;
    }
    let limit = AtomicUsize::new(limit.min(trial.len() - 1));
    zlib_within(BEST_LEVEL, &limit, |w| w.write_all(filtered)).unwrap_or(trial)
}

fn filter_rows(raster: &Raster, filter: Filter) -> Vec<u8> {
    let stride = raster.row_bytes + 1;
    let mut out = vec![0; stride * raster.height()];
    out.par_chunks_exact_mut(stride)
        .enumerate()
        .for_each_init(Vec::new, |scratch, (y, out)| {
            filter_row(raster, filter, y, out, scratch);
        });
    out
}

fn stream_rows(raster: &Raster, filter: Filter, out: &mut impl Write) -> io::Result<()> {
    let mut row = vec![0; raster.row_bytes + 1];
    let mut scratch = Vec::new();
    (0..raster.height()).try_for_each(|y| {
        filter_row(raster, filter, y, &mut row, &mut scratch);
        out.write_all(&row)
    })
}

fn filter_row(raster: &Raster, filter: Filter, y: usize, out: &mut [u8], scratch: &mut Vec<u8>) {
    let len = raster.row_bytes;
    let row = &raster.rows[y * len..][..len];
    let above: Cow<[u8]> = match y {
        0 => vec![0; len].into(),
        _ => raster.rows[(y - 1) * len..][..len].into(),
    };
    match filter {
        Filter::Fixed(t) => {
            out[0] = t;
            apply_filter(t, row, &above, raster.filter_bpp, &mut out[1..]);
        }
        Filter::MinSum => {
            scratch.resize(len, 0);
            let mut best_score = u64::MAX;
            for t in 0..5 {
                apply_filter(t, row, &above, raster.filter_bpp, scratch);
                let score = scratch
                    .iter()
                    .map(|&b| u64::from((b as i8).unsigned_abs()))
                    .sum();
                if score < best_score {
                    best_score = score;
                    out[0] = t;
                    out[1..].copy_from_slice(scratch);
                }
            }
        }
    }
}

fn apply_filter(t: u8, row: &[u8], prev: &[u8], bpp: usize, out: &mut [u8]) {
    // The first bpp bytes have no left neighbor; handled apart, they leave the main loop free to vectorize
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

fn assemble(head: &[u8], idat: &[u8]) -> Vec<u8> {
    // Two chunks with 12 bytes each around their data
    let mut png = Vec::with_capacity(head.len() + idat.len() + 24);
    png.extend_from_slice(head);
    write_chunk(&mut png, b"IDAT", &[idat]);
    write_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[&[u8]]) {
    let len: usize = data.iter().map(|part| part.len()).sum();
    out.extend_from_slice(&(len as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    for part in data {
        out.extend_from_slice(part);
    }
    let crc = crc32fast::hash(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode;
    use crate::fixtures::{assert_has_rotated_metadata, gradient, noise, rotated_metadata};

    #[test]
    fn lossless_roundtrip_truecolor() {
        for (gray, alpha) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut src = gradient(37, 23, 255);
            for [r, g, b, a] in src.as_chunks_mut::<4>().0 {
                if alpha {
                    *a = (*g).max(1);
                }
                if gray {
                    *g = *r;
                    *b = *r;
                }
            }
            let mut job = PngJob::new(37, 23, src.clone(), 256, 1.0, Metadata::default());
            let searched = job.encode(100, Effort::Search { cap: u64::MAX });
            for png in [searched, job.encode_once(100)] {
                assert_eq!(decode(&png.unwrap(), 1).unwrap().pixels.into_rgba(), src);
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
        let mut noise = noise();
        let tile: Vec<u8> = (0..16 * 16).map(|_| noise() % 8 * 36).collect();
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
        // A cap of 0 yields the trial; beyond HOPELESS_MARGIN, the checks below rely on COMPRESSIBLE_RATIO
        let estimate = job.encode(100, Effort::Search { cap: 0 }).unwrap();
        assert!(estimate.len() as f64 > best.len() as f64 * HOPELESS_MARGIN);

        let cap = best.len() as u64;
        assert_eq!(job.encode(100, Effort::Search { cap }).unwrap(), best);
        let over = job.encode(100, Effort::Search { cap: cap - 1 }).unwrap();
        assert!(over.len() as u64 > cap - 1);
    }

    #[test]
    fn lossy_respects_max_colors() {
        let src = gradient(64, 64, 255);
        let png = PngJob::new(64, 64, src, 16, 0.0, Metadata::default())
            .encode(80, Effort::Final)
            .unwrap();
        let rgba = decode(&png, 1).unwrap().pixels.into_rgba();
        let distinct: std::collections::HashSet<_> = rgba.as_chunks::<4>().0.iter().collect();
        assert!(distinct.len() <= 16);
    }

    #[test]
    fn finalizing_reuses_the_best_probe_when_a_lower_quality_finishes_last() {
        let src = gradient(128, 96, 255);
        let job = PngJob::new(128, 96, src, 256, 1.0, Metadata::default());
        let probe = Effort::Search { cap: u64::MAX };
        let searched = job.encode(80, probe).unwrap();
        job.encode(30, probe).unwrap();
        assert_eq!(
            job.probes.lock().unwrap().best.as_ref().unwrap().quality,
            80
        );
        let cached = job.encode(80, Effort::Final).unwrap();
        assert!(job.probes.lock().unwrap().best.is_none());
        assert!(cached.len() <= searched.len());
        assert_eq!(cached, job.encode(80, Effort::Final).unwrap());
        decode(&cached, 1).unwrap();
    }

    #[test]
    fn over_limit_probes_reuse_both_ends_regardless_of_order() {
        let src = gradient(64, 48, 255);
        let job = PngJob::new(64, 48, src, 256, 1.0, Metadata::default());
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
        let src = gradient(64, 64, 255);
        let mut job = PngJob::new(64, 64, src.clone(), 256, 1.0, Metadata::default());
        let probe = Effort::Search { cap: u64::MAX };
        job.encode(50, probe).unwrap();
        job.encode(60, Effort::Search { cap: 0 }).unwrap();
        job.disable_dither();
        assert!(job.probes.lock().unwrap().over.is_empty());
        job.encode(50, probe).unwrap();
        let after = job.encode(50, Effort::Final).unwrap();
        let fresh = PngJob::new(64, 64, src, 256, 0.0, Metadata::default())
            .encode(50, Effort::Final)
            .unwrap();
        assert_eq!(after, fresh);
    }

    #[test]
    fn writes_metadata() {
        let job = PngJob::new(8, 4, gradient(8, 4, 255), 256, 1.0, rotated_metadata());
        for quality in [100, 50] {
            assert_has_rotated_metadata(&job.encode(quality, Effort::Final).unwrap());
        }
    }
}
