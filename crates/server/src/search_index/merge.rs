//! Which segments to merge. Two limits shape it:
//! - no merged segment holds more than 1 / `SEGMENTS_TARGET` of the index, so a query over every
//!   document fans out over the search threads;
//! - a segment with more than `DELETED_MAX` deleted documents is rewritten alone, at most one
//!   per pass: a segment near the cap finds no partner to merge with, and kept its deleted
//!   documents (27 % of the production index) for ever.

use tantivy::SegmentMeta;
use tantivy::merge_policy::{MergeCandidate, MergePolicy};

/// Segments aim at this share of the index (at least `MIN_SEGMENT_DOCS`), so a query over
/// every document fans out over ~16 segments on the search threads instead of a few huge ones:
/// at 3.2 M documents Tantivy's default policy left segments of 1.04 M, 995 k and 684 k docs,
/// and the biggest one bounded the latency of every broad query.
pub const SEGMENTS_TARGET: u32 = 16;
pub const MIN_SEGMENT_DOCS: u32 = 200_000;
/// Deleted share from which a segment is rewritten without them.
pub const DELETED_MAX: f64 = 0.3;
/// Segments of one size class that are merged together (Tantivy's default).
const LEVEL_SEGMENTS: usize = 8;
/// Segments below this many documents are one size class, and are left to it: they are merged
/// (which drops their deleted documents) long before a rewrite would pay.
const SMALL_DOCS: u32 = 10_000;
/// Width of a size class, log2 (Tantivy's default).
const LEVEL_WIDTH: f64 = 0.75;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Segment {
    /// Documents written, deleted ones included.
    all: u32,
    live: u32,
}

/// Groups of positions in `segments` to merge; a group of one is a rewrite.
fn plan(segments: &[Segment]) -> Vec<Vec<usize>> {
    let total: u64 = segments.iter().map(|s| u64::from(s.live)).sum();
    let cap = (total / u64::from(SEGMENTS_TARGET)).max(u64::from(MIN_SEGMENT_DOCS));
    let mut by_size: Vec<usize> = (0..segments.len())
        .filter(|&i| u64::from(segments[i].live) <= cap)
        .collect();
    by_size.sort_by_key(|&i| segments[i].live);
    let class = |i: usize| f64::from(segments[i].live.max(SMALL_DOCS)).log2();
    let mut out = Vec::new();
    // Largest first: a size class starts at its largest segment.
    let mut rest = &by_size[..];
    while let Some(&largest) = rest.last() {
        let from = rest.partition_point(|&i| class(i) < class(largest) - LEVEL_WIDTH);
        let level = &rest[from..];
        rest = &rest[..from];
        if level.len() < LEVEL_SEGMENTS {
            continue;
        }
        // Smallest first, so that as many as possible fit under the cap.
        let mut group: Vec<usize> = Vec::new();
        let mut sum = 0u64;
        for &i in level {
            let n = u64::from(segments[i].live);
            if sum + n > cap {
                out.push(std::mem::take(&mut group));
                sum = 0;
            }
            group.push(i);
            sum += n;
        }
        out.push(group);
    }
    out.retain(|g| g.len() > 1);
    let deleted = |i: usize| segments[i].all - segments[i].live;
    let rewrite = (0..segments.len())
        .filter(|&i| {
            segments[i].all >= SMALL_DOCS
                && f64::from(deleted(i)) > DELETED_MAX * f64::from(segments[i].all)
                && !out.iter().any(|g| g.contains(&i))
        })
        .max_by_key(|&i| deleted(i));
    out.extend(rewrite.map(|i| vec![i]));
    out
}

#[derive(Debug)]
pub(super) struct CappedMergePolicy;

impl MergePolicy for CappedMergePolicy {
    fn compute_merge_candidates(&self, segments: &[SegmentMeta]) -> Vec<MergeCandidate> {
        let sizes: Vec<Segment> = segments
            .iter()
            .map(|s| Segment {
                all: s.max_doc(),
                live: s.num_docs(),
            })
            .collect();
        plan(&sizes)
            .into_iter()
            .map(|g| MergeCandidate(g.into_iter().map(|i| segments[i].id()).collect()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(all: u32, live: u32) -> Segment {
        Segment { all, live }
    }

    /// Segments near the cap with deleted documents: the state the production index was in.
    #[test]
    fn a_big_segment_is_rewritten_when_enough_is_deleted() {
        let mut s = vec![seg(200_000, 150_000); 14];
        assert_eq!(
            plan(&s),
            Vec::<Vec<usize>>::new(),
            "25 % deleted: left alone"
        );
        s[3] = seg(200_000, 130_000);
        s[9] = seg(200_000, 110_000);
        assert_eq!(plan(&s), vec![vec![9]], "one per pass, the worst first");
        s[9] = seg(110_000, 110_000);
        assert_eq!(plan(&s), vec![vec![3]]);
        // Larger than the cap: never merged with another, still rewritten.
        let mut big = vec![seg(1_000_000, 600_000)];
        assert_eq!(plan(&big), vec![vec![0]]);
        big[0] = seg(1_000_000, 750_000);
        assert!(plan(&big).is_empty());
        assert!(
            plan(&[seg(100, 10)]).is_empty(),
            "small ones wait for their class"
        );
        assert!(plan(&[]).is_empty());
    }

    #[test]
    fn groups_stay_under_the_cap_and_take_the_smallest_first() {
        let s: Vec<Segment> = [120, 90, 125, 80, 95, 110, 100, 85]
            .iter()
            .map(|n| seg(n * 1000, n * 1000))
            .collect();
        let got = plan(&s);
        for g in &got {
            let n: u32 = g.iter().map(|&i| s[i].live).sum();
            assert!(g.len() > 1 && n <= MIN_SEGMENT_DOCS, "{g:?}: {n}");
        }
        assert_eq!(got, vec![vec![3, 7], vec![1, 4]]);
        assert!(plan(&s[..7]).is_empty(), "seven of a class wait");
        assert_eq!(plan(&[seg(300, 300); 8]), vec![(0..8).collect::<Vec<_>>()]);
    }

    /// Two weeks of commits, a minute apart, on 2.5 million documents: the deleted share
    /// stays bounded, and so does what merges write for it.
    #[test]
    fn steady_churn_neither_piles_up_nor_rewrites_for_ever() {
        let mut segs = vec![seg(180_000, 180_000); 14];
        let (mut added, mut written) = (0u64, 0u64);
        let (updates, fresh) = (3000u32, 600u32);
        let mut worst = 0f64;
        let mut most = 0;
        for minute in 0..20_160u32 {
            let live: u64 = segs.iter().map(|s| u64::from(s.live)).sum();
            // Updated documents are spread over the segments by their live share.
            let mut left = updates;
            let n = segs.len() as u32;
            for (i, s) in segs.iter_mut().enumerate() {
                let share = u64::from(updates) * u64::from(s.live);
                // Rounded up on a different segment each time.
                let up = u32::from((i as u32 + minute) % n < n / 2);
                let gone = ((share / live) as u32 + up).min(left).min(s.live);
                s.live -= gone;
                left -= gone;
            }
            let batch = updates - left + fresh;
            segs.retain(|s| s.live > 0);
            segs.push(seg(batch, batch));
            added += u64::from(batch);
            // Merges finish before the next commit, and may lead to others.
            loop {
                let groups = plan(&segs);
                if groups.is_empty() {
                    break;
                }
                let mut merged = Vec::new();
                for g in &groups {
                    let n: u32 = g.iter().map(|&i| segs[i].live).sum();
                    written += u64::from(n);
                    merged.push(seg(n, n));
                }
                let gone: Vec<usize> = groups.concat();
                let mut i = 0;
                segs.retain(|_| {
                    i += 1;
                    !gone.contains(&(i - 1))
                });
                segs.extend(merged);
            }
            let all: u64 = segs.iter().map(|s| u64::from(s.all)).sum();
            let live: u64 = segs.iter().map(|s| u64::from(s.live)).sum();
            worst = worst.max(1.0 - live as f64 / all as f64);
            most = most.max(segs.len());
        }
        let per_doc = written as f64 / added as f64;
        eprintln!("deleted at most {worst:.2}, {most} segments, {per_doc:.1} written per added");
        assert!(worst < DELETED_MAX, "{worst}");
        assert!(per_doc < 8.0, "{per_doc}");
        assert!(most < 64, "{most}");
    }
}
