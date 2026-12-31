use std::ops::RangeInclusive;

use anyhow::Result;

pub enum Fit {
    Found {
        quality: u8,
        data: Vec<u8>,
    },
    /// With the smallest result tried
    Unreachable {
        quality: u8,
        data: Vec<u8>,
    },
}

pub struct SearchResult {
    pub fit: Fit,
    pub tries: u32,
    /// (quality, estimated size) in the order tried
    pub probes: Vec<(u8, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// For JPEG and WebP: interpolates between sizes, or bisects if that converges slowly
    Interpolate,
    /// Tries the ceiling, then bisects below it
    Ceiling,
    /// Tries lossless, the floor and the lossy ceiling, all at once if parallel, then bisects
    SplitCeiling { parallel: bool },
    /// Tries the floor, then gallops if that is near the cap, otherwise bisects
    Floor,
}

/// Up to this ratio of the cap to the floor's size, galloping takes fewer tries than bisection
const GALLOP_RATIO: f64 = 3.0;

/// Retest only qualities whose corrected estimate is this close to the cap
const RETEST_MARGIN: f64 = 1.3;

/// Finds the highest quality in [lo, hi] that takes at most `cap` bytes
pub fn fit_size(
    lo: u8,
    hi: u8,
    cap: u64,
    order: Order,
    lookahead: bool,
    mut encode: impl FnMut(&[u8]) -> Result<Vec<Vec<u8>>>,
) -> Result<SearchResult> {
    let lo = lo.min(hi);
    // Adjacent or equal bounds repeat a quality
    let mut first = match order {
        Order::Floor => vec![lo],
        Order::SplitCeiling { parallel: true } => vec![hi, hi.saturating_sub(1).max(lo), lo],
        Order::Interpolate | Order::Ceiling | Order::SplitCeiling { parallel: false } => vec![hi],
    };
    first.dedup();
    let mut search = Search::new(&mut encode, cap, lookahead);
    search.batch(&first)?;

    match order {
        Order::Interpolate => search.interpolate(lo, hi)?,
        Order::Floor => {
            // If the floor does not fit, nothing does
            if let Some((_, data)) = &search.best {
                if cap as f64 <= data.len() as f64 * GALLOP_RATIO {
                    search.gallop(hi)?;
                }
                search.bisect(lo, hi)?;
            }
        }
        Order::SplitCeiling { parallel: false } if search.best.is_none() && lo < hi => {
            if search.probe(lo, [None; 2])? && hi - lo > 1 {
                search.probe(hi - 1, [None; 2])?;
                search.bisect(lo, hi)?;
            }
        }
        Order::Ceiling | Order::SplitCeiling { .. } => search.bisect(lo, hi)?,
    }
    Ok(search.finish())
}

/// Tries higher qualities by galloping, then bisection, after a final size beat its estimate
pub fn climb(
    quality: u8,
    data: Vec<u8>,
    hi: u8,
    cap: u64,
    lookahead: bool,
    ready: Vec<Sample>,
    mut encode: impl FnMut(&[u8]) -> Result<Vec<Vec<u8>>>,
) -> Result<(u8, Vec<u8>, u32)> {
    let mut search = Search::new(&mut encode, cap, lookahead);
    search.ahead = ready;
    search.record(quality, data);
    search.gallop(hi)?;
    search.bisect(quality, hi)?;
    let tries = search.tries;
    match search.finish().fit {
        Fit::Found { quality, data } => Ok((quality, data, tries)),
        Fit::Unreachable { .. } => unreachable!("the starting quality fits"),
    }
}

/// The qualities [`climb`] tries first, for callers to encode ahead
pub fn climb_start(quality: u8, hi: u8) -> Vec<u8> {
    let mut start = Vec::new();
    if quality < hi {
        start.push(quality + 1);
        if quality + 1 < hi {
            start.push(quality.saturating_add(3).min(hi));
        }
    }
    start
}

/// Retests high qualities from the top, as [`climb`] can miss them when sizes are not monotonic
///
/// `gap` is the ratio of estimated to final size
pub fn retest_top(
    candidates: RangeInclusive<u8>,
    above: Option<u8>,
    cap: u64,
    gap: f64,
    probes: &[(u8, usize)],
    ready: &mut Vec<Sample>,
    mut encode: impl FnMut(u8) -> Result<Vec<u8>>,
) -> Result<Option<(u8, Vec<u8>)>> {
    for q in candidates.rev() {
        if above.is_some_and(|a| q <= a) {
            continue;
        }
        let estimate = probes
            .iter()
            .rev()
            .filter(|(p, _)| *p >= q)
            .min_by_key(|(p, _)| *p)
            .map(|&(_, size)| size);
        if estimate.is_none_or(|size| size as f64 / gap > cap as f64 * RETEST_MARGIN) {
            continue;
        }
        let i = match ready.iter().position(|(p, _)| *p == q) {
            Some(i) => i,
            None => {
                ready.push((q, encode(q)?));
                ready.len() - 1
            }
        };
        if ready[i].1.len() as u64 <= cap {
            return Ok(Some(ready.swap_remove(i)));
        }
    }
    Ok(None)
}

type Sample = (u8, Vec<u8>);
/// Returns one result per quality, in order
type Encode<'a> = &'a mut dyn FnMut(&[u8]) -> Result<Vec<Vec<u8>>>;

struct Search<'a> {
    encode: Encode<'a>,
    cap: u64,
    lookahead: bool,
    /// Encoded ahead of their turn
    ahead: Vec<Sample>,
    tries: u32,
    probes: Vec<(u8, usize)>,
    /// The highest quality that fits
    best: Option<Sample>,
    /// The lowest quality that does not fit
    fail: Option<Sample>,
}

impl<'a> Search<'a> {
    fn new(encode: Encode<'a>, cap: u64, lookahead: bool) -> Self {
        Self {
            encode,
            cap,
            lookahead,
            ahead: Vec::new(),
            tries: 0,
            probes: Vec::new(),
            best: None,
            fail: None,
        }
    }

    fn record(&mut self, q: u8, data: Vec<u8>) -> bool {
        self.probes.push((q, data.len()));
        let fits = data.len() as u64 <= self.cap;
        if fits {
            if self.best.as_ref().is_none_or(|(b, _)| q > *b) {
                self.best = Some((q, data));
            }
        } else if self.fail.as_ref().is_none_or(|(f, _)| q < *f) {
            self.fail = Some((q, data));
        }
        fits
    }

    fn batch(&mut self, qs: &[u8]) -> Result<()> {
        for (&q, data) in qs.iter().zip((self.encode)(qs)?) {
            self.tries += 1;
            self.record(q, data);
        }
        Ok(())
    }

    /// `next` holds the qualities that follow if `q` fits and if it does not
    fn probe(&mut self, q: u8, next: [Option<u8>; 2]) -> Result<bool> {
        let data = match self.ahead.iter().position(|(a, _)| *a == q) {
            Some(i) => self.ahead.swap_remove(i).1,
            None => {
                // Keep results that can still be of use
                let (l, h) = self.untested(0, 100);
                self.ahead.retain(|(a, _)| (l..=h).contains(&i32::from(*a)));
                let mut batch = vec![q];
                if self.lookahead {
                    batch.extend(
                        next.into_iter()
                            .flatten()
                            .filter(|p| !self.ahead.iter().any(|(a, _)| a == p)),
                    );
                }
                let mut encoded = (self.encode)(&batch)?.into_iter();
                let data = encoded.next().expect("every quality has a result");
                self.ahead.extend(batch.into_iter().skip(1).zip(encoded));
                data
            }
        };
        self.tries += 1;
        Ok(self.record(q, data))
    }

    /// Bounds between the best that fits and the lowest that does not, within [floor, ceiling]
    fn untested(&self, floor: u8, ceiling: u8) -> (i32, i32) {
        let low = self
            .best
            .as_ref()
            .map_or(i32::from(floor), |(b, _)| i32::from(*b) + 1);
        let high = self
            .fail
            .as_ref()
            .map_or(i32::from(ceiling), |(f, _)| i32::from(*f) - 1);
        (low, high)
    }

    fn bisect(&mut self, floor: u8, ceiling: u8) -> Result<()> {
        let (mut l, mut h) = self.untested(floor, ceiling);
        while let Some(mid) = midpoint(l, h) {
            let m = i32::from(mid);
            if self.probe(mid, [midpoint(m + 1, h), midpoint(l, m - 1)])? {
                l = m + 1;
            } else {
                h = m - 1;
            }
        }
        Ok(())
    }

    /// Log size is roughly linear; if only one side moves, use the slope of the last two probes
    fn estimate(&self, slow: bool) -> Option<i32> {
        let (lo, good) = self.best.as_ref()?;
        let (hi, bad) = self.fail.as_ref()?;
        let ((x, a), (y, b)) = match self.probes.as_slice() {
            [.., prev, last] if slow && !self.lookahead && prev.1 != last.1 => (*prev, *last),
            _ => ((*lo, good.len()), (*hi, bad.len())),
        };
        let t = (self.cap as f64 / a as f64).ln() / (b as f64 / a as f64).ln();
        Some((f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as i32)
    }

    fn interpolate(&mut self, floor: u8, ceiling: u8) -> Result<()> {
        let mut slow = 0;
        let (mut l, mut h) = self.untested(floor, ceiling);
        while let Some(mid) = midpoint(l, h) {
            let mut batch = Vec::with_capacity(3);
            if let Some(q) = self.estimate(slow > 0) {
                let q = q.clamp(l, h);
                batch.push(q as u8);
                if self.lookahead {
                    batch.extend((q > l).then_some((q - 1) as u8));
                    batch.extend((q < h).then_some((q + 1) as u8));
                }
            } else {
                batch.push(mid);
                if self.lookahead {
                    batch.extend(midpoint(i32::from(mid) + 1, h));
                    batch.extend(midpoint(l, i32::from(mid) - 1));
                }
            }
            self.batch(&batch)?;
            let previous = h - l + 1;
            (l, h) = self.untested(floor, ceiling);
            // Three rounds in a row that each rule out less than a quarter fall back to bisection
            if 4 * (h - l + 1) > 3 * previous {
                slow += 1;
            } else {
                slow = 0;
            }
            if slow == 3 {
                return self.bisect(floor, ceiling);
            }
        }
        Ok(())
    }

    fn gallop(&mut self, ceiling: u8) -> Result<()> {
        let mut step = 1;
        while let Some((best, _)) = &self.best {
            let (_, high) = self.untested(*best, ceiling);
            let best = i32::from(*best);
            if best >= high {
                break;
            }
            let q = (best + step).min(high);
            // A fit doubles the step again, a miss leaves the caller to bisect (best, q)
            let next = [
                (q < high).then(|| (q + step * 2).min(high) as u8),
                midpoint(best + 1, q - 1),
            ];
            if !self.probe(q as u8, next)? {
                break;
            }
            step *= 2;
        }
        Ok(())
    }

    fn finish(self) -> SearchResult {
        let fit = match (self.best, self.fail) {
            (Some((quality, data)), _) => Fit::Found { quality, data },
            (None, Some((quality, data))) => Fit::Unreachable { quality, data },
            (None, None) => unreachable!("at least one quality was encoded"),
        };
        SearchResult {
            fit,
            tries: self.tries,
            probes: self.probes,
        }
    }
}

fn midpoint(l: i32, h: i32) -> Option<u8> {
    (l <= h).then(|| (l + (h - l) / 2) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARALLEL: Order = Order::SplitCeiling { parallel: true };
    const SEQUENTIAL: Order = Order::SplitCeiling { parallel: false };

    fn linear(q: u8) -> Vec<u8> {
        vec![0; usize::from(q) * 10]
    }

    fn single(qs: &[u8]) -> Result<Vec<Vec<u8>>> {
        Ok(qs.iter().copied().map(linear).collect())
    }

    fn found(r: &SearchResult) -> Option<u8> {
        match r.fit {
            Fit::Found { quality, .. } => Some(quality),
            Fit::Unreachable { .. } => None,
        }
    }

    fn size_of(r: &SearchResult) -> usize {
        match &r.fit {
            Fit::Found { data, .. } | Fit::Unreachable { data, .. } => data.len(),
        }
    }

    #[test]
    fn ceiling_fits_in_one_try() {
        let r = fit_size(1, 80, 10_000, Order::Ceiling, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(80), 1));
    }

    #[test]
    fn ceiling_unreachable_bisects_down_to_floor() {
        let r = fit_size(1, 95, 5, Order::Ceiling, false, single).unwrap();
        assert_eq!((found(&r), r.tries, size_of(&r)), (None, 7, 10));
    }

    #[test]
    fn interpolation_finds_the_boundary_without_duplicate_encodes() {
        for parallel in [false, true] {
            for cap in [0, 9, 10, 11, 127, 256, 257, 511, 512, 4095, 4096] {
                let mut seen = Vec::new();
                let r = fit_size(1, 12, cap, Order::Interpolate, parallel, |qs| {
                    for &q in qs {
                        assert!(!seen.contains(&q));
                        seen.push(q);
                    }
                    Ok(qs.iter().map(|q| vec![0; 1 << q]).collect())
                })
                .unwrap();
                let expected = (1..=12).rev().find(|&q| (1u64 << q) <= cap);
                assert_eq!(found(&r), expected);
                if cap == 256 {
                    assert_eq!(
                        seen,
                        if parallel {
                            vec![12, 6, 9, 3, 8, 7]
                        } else {
                            vec![12, 6, 8, 9]
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn interpolation_falls_back_on_a_plateau() {
        let r = fit_size(1, 95, 10, Order::Interpolate, false, |qs| {
            Ok(qs
                .iter()
                .map(|&q| vec![0; if q < 90 { 10 } else { 1000 }])
                .collect())
        })
        .unwrap();
        assert_eq!(found(&r), Some(89));
        assert!(r.tries <= 10);
    }

    #[test]
    fn parallel_first_round_tries_three_candidates() {
        let r = fit_size(1, 80, 10_000, PARALLEL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(80), 3));
    }

    #[test]
    fn equal_bounds_encode_once() {
        let r = fit_size(50, 50, 10_000, PARALLEL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(50), 1));
        let r = fit_size(50, 51, 10_000, PARALLEL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(51), 2));
        let r = fit_size(50, 50, 5, SEQUENTIAL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (None, 1));
    }

    #[test]
    fn sequential_split_stops_when_floor_fails() {
        let r = fit_size(1, 100, 5, SEQUENTIAL, false, single).unwrap();
        assert_eq!((found(&r), r.tries, size_of(&r)), (None, 2, 10));
    }

    #[test]
    fn sequential_split_checks_lossy_ceiling_before_bisection() {
        let r = fit_size(1, 100, 555, SEQUENTIAL, false, single).unwrap();
        assert_eq!(&r.probes[..3], &[(100, 1000), (1, 10), (99, 990)]);
        assert_eq!((found(&r), r.tries), (Some(55), 10));
        let r = fit_size(1, 100, 10_000, SEQUENTIAL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(100), 1));
    }

    #[test]
    fn floor_fails_in_one_try() {
        let r = fit_size(1, 95, 5, Order::Floor, false, single).unwrap();
        assert_eq!((found(&r), r.tries, size_of(&r)), (None, 1, 10));
    }

    #[test]
    fn floor_gallops_when_cap_is_near_floor_size() {
        // Ratio 2.5: gallops to 2 and 4, then bisects to 3
        let r = fit_size(1, 95, 25, Order::Floor, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(2), 4));
    }

    #[test]
    fn floor_bisects_when_cap_is_far_from_floor_size() {
        // Ratio 55.5, for which galloping would take 12 tries
        let r = fit_size(1, 95, 555, Order::Floor, false, single).unwrap();
        assert_eq!(found(&r), Some(55));
        assert!(r.tries <= 8, "{} tries", r.tries);
    }

    #[test]
    fn parallel_unreachable_stops_after_first_round() {
        let r = fit_size(1, 95, 5, PARALLEL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (None, 3));
    }

    #[test]
    fn finds_highest_quality_under_cap() {
        for order in [Order::Ceiling, PARALLEL, SEQUENTIAL, Order::Floor] {
            let r = fit_size(1, 95, 555, order, false, single).unwrap();
            assert_eq!(found(&r), Some(55), "{order:?}");
            assert!(r.tries <= 10, "{order:?}: {} tries", r.tries);
        }
    }

    #[test]
    fn exact_lower_bound() {
        let r = fit_size(10, 95, 100, Order::Ceiling, false, single).unwrap();
        assert_eq!(found(&r), Some(10));
    }

    #[test]
    fn parallel_first_round_tries_the_second_ceiling() {
        let r = fit_size(1, 100, 990, PARALLEL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(99), 3));
        let r = fit_size(1, 100, 990, SEQUENTIAL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(99), 3));
        let r = fit_size(99, 100, 990, SEQUENTIAL, false, single).unwrap();
        assert_eq!((found(&r), r.tries), (Some(99), 2));
    }

    #[test]
    fn unreachable_returns_smallest() {
        for order in [Order::Ceiling, Order::Interpolate, PARALLEL, SEQUENTIAL] {
            let r = fit_size(10, 95, 50, order, false, single).unwrap();
            match r.fit {
                Fit::Unreachable { quality, data } => {
                    assert_eq!((quality, data.len()), (10, 100), "{order:?}")
                }
                Fit::Found { .. } => panic!("{order:?} should not fit"),
            }
        }
    }

    #[test]
    fn zero_lower_bound_does_not_underflow() {
        let r = fit_size(0, 0, 1, Order::Ceiling, false, |qs| {
            Ok(qs.iter().map(|_| vec![0; 5]).collect())
        })
        .unwrap();
        assert!(matches!(r.fit, Fit::Unreachable { quality: 0, .. }));
        assert_eq!(r.tries, 1);
        let r = fit_size(0, 100, 0, Order::Ceiling, false, single).unwrap();
        assert_eq!(found(&r), Some(0));
    }

    #[test]
    fn never_returns_oversized_on_non_monotonic_sizes() {
        let bumpy = |qs: &[u8]| {
            Ok(qs
                .iter()
                .map(|&q| vec![0; if q == 60 { 100 } else { usize::from(q) * 10 }])
                .collect())
        };
        for order in [Order::Ceiling, Order::Interpolate] {
            let r = fit_size(1, 95, 450, order, false, bumpy).unwrap();
            match r.fit {
                Fit::Found { data, .. } => assert!(data.len() <= 450),
                Fit::Unreachable { .. } => panic!("should fit"),
            }
        }
    }

    #[test]
    fn probes_record_every_try() {
        let r = fit_size(1, 95, 555, Order::Ceiling, false, single).unwrap();
        assert_eq!(r.probes.len() as u32, r.tries);
        assert_eq!(r.probes[0], (95, 950));
    }

    #[test]
    fn climb_finds_higher_quality_that_fits() {
        let (q, data, tries) = climb(40, linear(40), 95, 555, false, vec![], single).unwrap();
        assert_eq!((q, data.len()), (55, 550));
        // Gallops to 41, 43, 47, 55 and 71, then bisects 56..=70 in 4 tries
        assert_eq!(tries, 9);
    }

    #[test]
    fn climb_stops_at_ceiling() {
        let (q, _, tries) = climb(90, linear(90), 95, 10_000, false, vec![], single).unwrap();
        assert_eq!(q, 95);
        assert!(tries <= 3);
        let (q, _, tries) = climb(95, linear(95), 95, 10_000, false, vec![], single).unwrap();
        assert_eq!((q, tries), (95, 0));
    }

    #[test]
    fn climb_reuses_prepared_and_retested_finals() {
        let mut ready = vec![(41, linear(41)), (43, linear(43))];
        let hit = retest_top(47..=47, Some(40), 460, 1.0, &[(47, 470)], &mut ready, |q| {
            Ok(linear(q))
        })
        .unwrap();
        assert!(hit.is_none());
        let (q, _, _) = climb(40, linear(40), 47, 460, true, ready, |qs| {
            assert!(qs.iter().all(|q| ![41, 43, 47].contains(q)));
            single(qs)
        })
        .unwrap();
        assert_eq!(q, 46);
    }

    /// Like a screenshot with a palette, whose final sizes are smaller at both ends
    fn u_final(q: u8) -> Vec<u8> {
        let size = match q {
            0..=3 => 6_788,
            4..=97 => 7_400,
            98..=99 => 7_160,
            _ => 7_172,
        };
        vec![0; size]
    }

    fn u_finals(qs: &[u8]) -> Result<Vec<Vec<u8>>> {
        Ok(qs.iter().copied().map(u_final).collect())
    }

    fn u_estimate(qs: &[u8]) -> Result<Vec<Vec<u8>>> {
        Ok(qs
            .iter()
            .map(|&q| vec![0; u_final(q).len() * 6 / 5])
            .collect())
    }

    #[test]
    fn retest_reaches_top_candidate_misjudged_by_estimate() {
        let cap = 7_168;
        let r = fit_size(1, 100, cap, PARALLEL, false, u_estimate).unwrap();
        let Fit::Unreachable { quality, .. } = r.fit else {
            panic!("the estimates should not fit");
        };
        assert_eq!(quality, 1);
        let (q, _, _) = climb(1, u_final(1), 99, cap, false, vec![], u_finals).unwrap();
        assert_eq!(q, 3, "galloping stops at the peak at q4");

        let mut tries = 0;
        let hit = retest_top(99..=100, Some(q), cap, 1.0, &r.probes, &mut vec![], |q| {
            tries += 1;
            Ok(u_final(q))
        })
        .unwrap();
        assert_eq!(hit.map(|(q, d)| (q, d.len())), Some((99, 7_160)));
        assert_eq!(
            tries, 2,
            "q100 comes first and does not fit at 7172, then q99"
        );
    }

    #[test]
    fn retest_prefers_lossless_when_it_fits() {
        let probes = [(100, 8_606), (99, 8_592)];
        let hit = retest_top(99..=100, Some(99), 7_680, 1.0, &probes, &mut vec![], |q| {
            Ok(u_final(q))
        })
        .unwrap();
        assert_eq!(hit.map(|(q, _)| q), Some(100));
    }

    #[test]
    fn retest_skips_estimates_far_above_cap() {
        let probes = [(100, 50_000), (99, 20_000)];
        let hit = retest_top(
            99..=100,
            None,
            7_168,
            1.0,
            &probes,
            &mut vec![],
            |_| -> Result<Vec<u8>> { panic!("estimates far above the cap must not be encoded") },
        )
        .unwrap();
        assert!(hit.is_none());
    }

    #[test]
    fn retest_scales_estimates_by_measured_gap() {
        // Estimates 50% above the final sizes, beyond RETEST_MARGIN
        let probes = [(100, 10_758), (99, 10_740)];
        let hit = retest_top(
            99..=100,
            None,
            7_168,
            1.0,
            &probes,
            &mut vec![],
            |_| -> Result<Vec<u8>> { panic!("estimates far above the cap must not be encoded") },
        )
        .unwrap();
        assert!(hit.is_none());
        let hit = retest_top(99..=100, None, 7_168, 1.5, &probes, &mut vec![], |q| {
            Ok(u_final(q))
        })
        .unwrap();
        assert_eq!(hit.map(|(q, _)| q), Some(99));
    }

    #[test]
    fn retest_borrows_estimate_for_untested_quality() {
        let probes = [(100, 8_606), (1, 8_146)];
        let mut tested = Vec::new();
        let hit = retest_top(99..=100, None, 7_168, 1.0, &probes, &mut vec![], |q| {
            tested.push(q);
            Ok(u_final(q))
        })
        .unwrap();
        assert_eq!(tested, [100, 99]);
        assert_eq!(hit.map(|(q, _)| q), Some(99));
    }

    #[test]
    fn retest_respects_candidates_and_above() {
        let probes = [(100, 7_000)];
        let hit = retest_top(100..=100, None, 7_168, 1.0, &probes, &mut vec![], |q| {
            Ok(u_final(q))
        })
        .unwrap();
        assert!(
            hit.is_none(),
            "q99 is not a candidate, and q100 does not fit at 7172"
        );
        let hit = retest_top(
            99..=100,
            Some(100),
            10_000,
            1.0,
            &probes,
            &mut vec![],
            |_| -> Result<Vec<u8>> { panic!("the highest quality must not be retested") },
        )
        .unwrap();
        assert!(hit.is_none());
    }

    #[test]
    fn lookahead_keeps_results_and_tries() {
        fn check(encode: impl Fn(&[u8]) -> Result<Vec<Vec<u8>>>) {
            for cap in [5, 25, 95, 333, 555, 949, 10_000] {
                for order in [Order::Ceiling, PARALLEL, SEQUENTIAL, Order::Floor] {
                    let [plain, ahead] = [false, true].map(|lookahead| {
                        let r = fit_size(1, 95, cap, order, lookahead, &encode).unwrap();
                        (found(&r), size_of(&r), r.tries, r.probes)
                    });
                    assert_eq!(plain, ahead, "{order:?} {cap}");
                }
                for start in [1, 9, 33] {
                    let data = encode(&[start]).unwrap().remove(0);
                    if data.len() as u64 > cap {
                        continue;
                    }
                    let [plain, ahead] = [false, true].map(|lookahead| {
                        climb(start, data.clone(), 95, cap, lookahead, vec![], &encode).unwrap()
                    });
                    assert_eq!(plain, ahead, "climbing from {start} with a cap of {cap}");
                }
            }
        }
        check(single);
        check(|qs| {
            let size = |q: u8| {
                if q.is_multiple_of(7) {
                    100
                } else {
                    usize::from(q) * 10
                }
            };
            Ok(qs.iter().map(|&q| vec![0; size(q)]).collect())
        });
    }

    #[test]
    fn lookahead_encodes_upcoming_qualities_together() {
        let mut rounds = Vec::new();
        let r = fit_size(1, 95, 555, Order::Ceiling, true, |qs| {
            rounds.push(qs.to_vec());
            single(qs)
        })
        .unwrap();
        assert_eq!((found(&r), r.tries), (Some(55), 8));
        // Each round includes the next step for either outcome
        assert_eq!(
            rounds,
            [
                vec![95],
                vec![47, 71, 23],
                vec![59, 65, 53],
                vec![56, 57, 54],
                vec![55]
            ]
        );
    }

    #[test]
    fn climb_start_matches_the_first_round() {
        for (quality, hi) in [(40, 95), (93, 95), (94, 95), (95, 95)] {
            let mut rounds = Vec::new();
            climb(quality, linear(quality), hi, 10_000, true, vec![], |qs| {
                rounds.push(qs.to_vec());
                single(qs)
            })
            .unwrap();
            let first = rounds.first().cloned().unwrap_or_default();
            assert_eq!(first, climb_start(quality, hi), "from {quality}");
        }
    }
}
