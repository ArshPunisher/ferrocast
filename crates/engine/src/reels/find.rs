//! Which parts of a recording are worth a reel (docs/plan/REELS.md, "Finding moments"). Pure: it is
//! given what was heard and what happened, and answers with stretches of time and the reasons.

use serde::{Deserialize, Serialize};

/// Loudness readings a second.
pub const RATE: usize = 4;
pub const MIN_LEN: u64 = 12_000;
pub const MAX_LEN: u64 = 58_000;
pub const MAX_MOMENTS: usize = 10;
/// No recording is read past this: a damaged file can claim any length.
pub const MOST_MS: u64 = 24 * 3_600_000;
/// Chat answers late: what it reacted to is somewhere in the time before.
const REACT_MS: u64 = 25_000;
/// Peaks closer than this are one moment.
const JOIN_MS: u64 = 20_000;
/// A pause is looked for this far around a cut.
const SNAP_MS: u64 = 2_500;
/// Quieter than this is silence, whatever the rest is like.
const SILENT_DB: f32 = -60.0;
/// Below this nothing stood out.
const ENOUGH: f32 = 1.2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhyKind {
    ChatSpike,
    BigTip,
    Raid,
    GiftedSubs,
    ClipThat,
    Loud,
    Laugh,
    Words,
    Manual,
    /// Nothing stood out: where the most was going on.
    Busy,
}

impl WhyKind {
    pub fn label(self) -> &'static str {
        match self {
            WhyKind::ChatSpike => "Chat went fast",
            WhyKind::BigTip => "A tip came in",
            WhyKind::Raid => "A raid came in",
            WhyKind::GiftedSubs => "Gifts came in",
            WhyKind::ClipThat => "You saved a clip",
            WhyKind::Loud => "You got loud",
            WhyKind::Laugh => "You laughed",
            WhyKind::Words => "You said it was good",
            WhyKind::Manual => "You marked it",
            WhyKind::Busy => "You talked most here",
        }
    }

    /// How much one of these is worth beside a clear shout (about 1).
    fn weight(self) -> f32 {
        match self {
            WhyKind::Manual | WhyKind::ClipThat => 3.0,
            WhyKind::ChatSpike => 2.0,
            WhyKind::Raid | WhyKind::Laugh => 1.4,
            WhyKind::BigTip | WhyKind::GiftedSubs | WhyKind::Words => 1.0,
            WhyKind::Loud | WhyKind::Busy => 0.0,
        }
    }
}

/// Something that happened, at a time in the recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub at: u64,
    pub kind: WhyKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Moment {
    pub start: u64,
    pub end: u64,
    /// 0 to 100.
    pub score: u8,
    /// The strongest first.
    pub why: Vec<WhyKind>,
}

/// The stream's own usual level, and how far it normally moves, without the silences.
fn usual(loud: &[f32]) -> Option<(f32, f32)> {
    let mut heard: Vec<f32> = loud.iter().copied().filter(|d| d.is_finite() && *d > SILENT_DB).collect();
    // Hardly a sound in it: whatever is well above silence stands out.
    if heard.len() * 5 < loud.len() {
        return Some((SILENT_DB + 10.0, 4.0));
    }
    if heard.len() < RATE * 5 {
        return None;
    }
    heard.sort_by(f32::total_cmp);
    let middle = heard[heard.len() / 2];
    let mut off: Vec<f32> = heard.iter().map(|d| (d - middle).abs()).collect();
    off.sort_by(f32::total_cmp);
    // A very even voice would otherwise make every small rise a shout.
    Some((middle, off[off.len() / 2].max(2.0)))
}

/// How far above the usual each second is, 0 to 3.
fn shouts(loud: &[f32], secs: usize) -> Vec<f32> {
    let Some((middle, spread)) = usual(loud) else { return vec![0.0; secs] };
    (0..secs)
        .map(|s| {
            let part = loud.get(s * RATE..((s + 1) * RATE).min(loud.len())).unwrap_or(&[]);
            let sum: f32 = part.iter().map(|d| if d.is_finite() { *d } else { SILENT_DB }).sum();
            if part.is_empty() {
                0.0
            } else {
                ((sum / part.len() as f32 - middle) / spread / 1.5 - 1.0).clamp(0.0, 3.0)
            }
        })
        .collect()
}

/// What a mark adds to the second that starts `before` ms ahead of it: a streamer's own word is
/// about what just happened; chat needs a few seconds to type.
fn reach(kind: WhyKind, before: u64) -> f32 {
    if before > REACT_MS {
        return 0.0;
    }
    match kind {
        WhyKind::Words | WhyKind::Laugh => {
            if before <= 4_000 {
                1.0
            } else {
                0.2
            }
        }
        _ => {
            let peak = 8_000.0;
            let b = before as f32;
            if b <= peak { 0.5 + 0.5 * b / peak } else { 1.0 - (b - peak) / (REACT_MS as f32 - peak + 1.0) }
        }
    }
}

/// The quietest reading near `at`, never outside `lo..=hi`.
fn pause_near(loud: &[f32], at: u64, lo: u64, hi: u64) -> u64 {
    let step = 1000 / RATE as u64;
    let from = at.saturating_sub(SNAP_MS).max(lo).div_ceil(step);
    let to = (at + SNAP_MS).min(hi) / step;
    let at = at.clamp(lo, hi);
    (from..=to)
        .filter_map(|i| loud.get(i as usize).map(|d| (i * step, if d.is_finite() { *d } else { -120.0 })))
        // Of equally quiet places, the nearest.
        .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.abs_diff(at).cmp(&b.0.abs_diff(at))))
        .map_or(at, |(t, _)| t)
}

/// The best moments of a recording `total` ms long, in the order they happened. `loud` is dBFS,
/// [`RATE`] readings a second. When nothing stood out, where the most was said; empty when there
/// was nothing to hear either.
pub fn pick(total: u64, loud: &[f32], marks: &[Mark], max: usize) -> Vec<Moment> {
    let total = total.min(MOST_MS);
    let found = stand_out(total, loud, marks, max);
    if found.is_empty() { busiest(total, loud, max.min(MAX_BUSY)) } else { found }
}

/// Of an even recording, this many parts at most.
const MAX_BUSY: usize = 3;
const BUSY_LEN: u64 = 30_000;

/// The parts with the most sound in them, half a minute each, apart from each other.
fn busiest(total: u64, loud: &[f32], max: usize) -> Vec<Moment> {
    // How much of each second is more than silence, louder counting a little more.
    let secs = (total / 1000) as usize;
    let sound: Vec<f32> = (0..secs)
        .map(|s| {
            let part = loud.get(s * RATE..((s + 1) * RATE).min(loud.len())).unwrap_or(&[]);
            let sum: f32 = part
                .iter()
                .filter(|d| d.is_finite() && **d > SILENT_DB + 15.0)
                .map(|d| 1.0 + (d / 60.0).max(-1.0))
                .sum();
            sum / RATE as f32
        })
        .collect();
    let len = ((BUSY_LEN / 1000) as usize).min(secs);
    if len < (MIN_LEN / 1000) as usize {
        return Vec::new();
    }
    let mut sums = vec![0.0_f32; secs - len + 1];
    sums[0] = sound[..len].iter().sum();
    for s in 1..sums.len() {
        sums[s] = sums[s - 1] - sound[s - 1] + sound[s + len - 1];
    }
    let mut out: Vec<Moment> = Vec::new();
    while out.len() < max {
        let clear = |s: usize| out.iter().all(|m| s as u64 * 1000 >= m.end || (s + len) as u64 * 1000 <= m.start);
        // A quarter of it at least has to be sound.
        let best = (0..sums.len())
            .filter(|s| clear(*s) && sums[*s] >= len as f32 * 0.25)
            .max_by(|a, b| sums[*a].total_cmp(&sums[*b]).then(b.cmp(a)));
        let Some(s) = best else { break };
        let (lo, hi) = (s as u64 * 1000, (s + len) as u64 * 1000);
        // Only inwards, so two parts never share a second.
        let start = pause_near(loud, lo, lo, (lo + SNAP_MS).min(hi - MIN_LEN));
        let end = pause_near(loud, hi, (hi - SNAP_MS).max(start + MIN_LEN).min(hi), hi);
        if end - start < MIN_LEN {
            break;
        }
        out.push(Moment { start, end, score: 20, why: vec![WhyKind::Busy] });
    }
    out.sort_by_key(|m| m.start);
    out
}

fn stand_out(total: u64, loud: &[f32], marks: &[Mark], max: usize) -> Vec<Moment> {
    let secs = total.div_ceil(1000) as usize;
    if total == 0 || max == 0 {
        return Vec::new();
    }
    let shout = shouts(loud, secs);
    let mut heat = shout.clone();
    for m in marks.iter().filter(|m| m.at <= total) {
        let last = (m.at / 1000) as usize;
        let first = last.saturating_sub((REACT_MS / 1000) as usize);
        for (s, h) in heat.iter_mut().enumerate().take(last + 1).skip(first) {
            *h += m.kind.weight() * reach(m.kind, m.at - s as u64 * 1000);
        }
    }
    // Five seconds together, so one cough isn't a moment.
    let smooth: Vec<f32> = (0..secs)
        .map(|s| {
            let part = &heat[s.saturating_sub(2)..(s + 3).min(secs)];
            part.iter().sum::<f32>() / part.len() as f32
        })
        .collect();

    let mut free = vec![true; secs];
    let mut found: Vec<(f32, u64, u64)> = Vec::new();
    while found.len() < max.min(MAX_MOMENTS) {
        let Some(top) = (0..secs).filter(|s| free[*s]).max_by(|a, b| smooth[*a].total_cmp(&smooth[*b]).then(b.cmp(a)))
        else {
            break;
        };
        let best = smooth[top];
        if best < ENOUGH {
            break;
        }
        // Outward from the top while it stays warm; a short lull inside a moment is part of it.
        let warm = |s: usize| free[s] && smooth[s] >= (best * 0.4).max(ENOUGH * 0.5);
        let grow = |step: isize| {
            let (mut edge, mut at, mut lull) = (top, top as isize + step, 0);
            while at >= 0 && (at as usize) < secs && free[at as usize] && lull < (JOIN_MS / 1000) as usize {
                if warm(at as usize) {
                    (edge, lull) = (at as usize, 0);
                } else {
                    lull += 1;
                }
                if top.abs_diff(at as usize) as u64 * 1000 >= MAX_LEN * 2 / 3 {
                    break;
                }
                at += step;
            }
            edge as u64 * 1000
        };
        let (first, last) = (grow(-1), grow(1) + 1000);
        // The free stretch around the top: moments never share a second.
        let lo = (0..top).rev().find(|s| !free[*s]).map_or(0, |s| (s as u64 + 1) * 1000);
        let hi = (top..secs).find(|s| !free[*s]).map_or(total, |s| s as u64 * 1000).min(total);
        let (mut start, mut end) = (first.saturating_sub(3_000).max(lo), (last + 2_000).min(hi));
        if end - start < MIN_LEN {
            // The build-up says more than what follows.
            start = end.saturating_sub(MIN_LEN + 1_000).max(lo);
            end = end.max(start + MIN_LEN).min(hi);
        }
        if end - start > MAX_LEN {
            let peak = top as u64 * 1000;
            start = start.max(peak.saturating_sub(MAX_LEN * 3 / 5));
            end = end.min(start + MAX_LEN);
        }
        let start = pause_near(loud, start, lo.max(end.saturating_sub(MAX_LEN)), end.saturating_sub(MIN_LEN).max(lo));
        let end = pause_near(loud, end, (start + MIN_LEN).min(hi), (start + MAX_LEN).min(hi));
        // Taken either way, so a stretch too short to use can't be found again.
        let (a, b) = ((start / 1000) as usize, (end.div_ceil(1000) as usize).min(secs));
        free[a.min(top)..b.max(top + 1)].fill(false);
        if end - start >= MIN_LEN {
            found.push((best, start, end));
        }
    }

    found.sort_by_key(|f| f.1);
    found
        .into_iter()
        .map(|(best, start, end)| {
            let mut worth: Vec<(WhyKind, f32)> = Vec::new();
            let mut add = |k: WhyKind, w: f32| match worth.iter_mut().find(|x| x.0 == k) {
                Some(x) => x.1 = x.1.max(w),
                None => worth.push((k, w)),
            };
            // A mark counts when what it was about is in the clip.
            for m in marks.iter().filter(|m| m.at >= start && m.at <= (end + REACT_MS).min(total)) {
                add(m.kind, m.kind.weight());
            }
            let peak = shout[(start / 1000) as usize..(end.div_ceil(1000) as usize).min(secs)]
                .iter()
                .fold(0.0_f32, |a, b| a.max(*b));
            if peak >= 0.8 {
                add(WhyKind::Loud, peak * 0.8);
            }
            worth.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            let score = (100.0 * (1.0 - (-best / 2.5).exp())).round().clamp(1.0, 100.0) as u8;
            Moment { start, end, score, why: worth.into_iter().map(|w| w.0).collect() }
        })
        .collect()
}

/// What people say when something good happens. Whole words, any case; Hindi as Whisper writes it.
const SAID: &[&str] = &[
    "no way",
    "let's go",
    "lets go",
    "oh my god",
    "clip that",
    "clip it",
    "insane",
    "what a shot",
    "are you kidding",
    "clutch",
    "unbelievable",
    "kya baat",
    "kya shot",
    "bhai bhai",
    "mazaa aa gaya",
    "maza aa gaya",
    "arre bhai",
    "gajab",
    "ek number",
    "क्या बात",
    "क्या शॉट",
    "मज़ा आ गया",
    "मजा आ गया",
    "गजब",
    "अरे भाई",
    "भाई भाई",
];
const LAUGH: &[&str] = &["haha", "hahaha", "hahahaha", "[laughter]", "(laughs)", "(laughing)", "हाहा", "हाहाहा"];

/// What a spoken line is worth, if anything.
pub fn said(text: &str) -> Option<WhyKind> {
    // Letters and marks stay (Hindi vowel signs are marks, not letters), the rest is a space.
    let low = text.to_lowercase().replace('\u{2019}', "'");
    let plain: String = low
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '\'' || ('\u{0900}'..='\u{0963}').contains(&c) { c } else { ' ' })
        .collect();
    let line = format!(" {} ", plain.split_whitespace().collect::<Vec<_>>().join(" "));
    let has = |w: &&str| line.contains(&format!(" {w} "));
    if LAUGH.iter().any(|w| if w.starts_with(['[', '(']) { low.contains(w) } else { has(w) }) {
        Some(WhyKind::Laugh)
    } else if SAID.iter().any(has) {
        Some(WhyKind::Words)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A quiet talk with small ups and downs and a pause every 7 s, and louder stretches.
    fn talk(secs: usize, loud: &[(usize, usize)]) -> Vec<f32> {
        (0..secs * RATE)
            .map(|i| {
                let s = i / RATE;
                if loud.iter().any(|(a, b)| (*a..*b).contains(&s)) {
                    -12.0
                } else if s.is_multiple_of(7) && i.is_multiple_of(RATE) {
                    -50.0
                } else {
                    -30.0 + (i * 7 % 5) as f32
                }
            })
            .collect()
    }

    fn check(found: &[Moment], total: u64) {
        for m in found {
            assert!(m.end <= total && (MIN_LEN..=MAX_LEN).contains(&(m.end - m.start)), "{m:?}");
            assert!(!m.why.is_empty() && (1..=100).contains(&m.score), "{m:?}");
        }
        for w in found.windows(2) {
            assert!(w[0].end <= w[1].start, "{w:?}");
        }
    }

    #[test]
    fn an_even_recording_still_gives_its_busiest_parts() {
        // A minute and three quarters of steady talk, then a minute of nothing.
        let mut loud = vec![-20.0; 105 * RATE];
        loud.extend(vec![-75.0; 60 * RATE]);
        let found = pick(165_000, &loud, &[], 10);
        check(&found, 165_000);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found.iter().all(|m| m.why == [WhyKind::Busy] && m.end <= 106_000), "{found:?}");
        assert_eq!(pick(165_000, &loud, &[], 1).len(), 1);
        // Twelve seconds is the shortest there is.
        check(&pick(12_000, &loud[..12 * RATE], &[], 10), 12_000);
        // A pause near its start must not cut it below the shortest, which would find nothing.
        let mut short = loud[..12 * RATE].to_vec();
        short[RATE] = -40.0;
        assert_eq!(pick(12_000, &short, &[], 10).len(), 1);
    }

    #[test]
    fn in_a_calm_stream_nothing_stands_out() {
        assert_eq!(stand_out(600_000, &talk(600, &[]), &[], 10), vec![]);
        assert_eq!(stand_out(600_000, &vec![-90.0; 2400], &[], 10), vec![]);
        assert_eq!(stand_out(600_000, &vec![f32::NEG_INFINITY; 2400], &[], 10), vec![]);
        assert_eq!(stand_out(0, &[], &[], 10), vec![]);
        assert_eq!(stand_out(600_000, &[], &[], 10), vec![]);
    }

    #[test]
    fn a_shout_is_found_and_cut_at_pauses() {
        let loud = talk(600, &[(300, 306)]);
        let found = pick(600_000, &loud, &[], 10);
        check(&found, 600_000);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].start < 300_000 && found[0].end >= 306_000, "{found:?}");
        assert_eq!(found[0].why, vec![WhyKind::Loud]);
        assert_eq!(loud[(found[0].start / 250) as usize], -50.0, "starts in a pause: {found:?}");
        assert_eq!(loud[(found[0].end / 250) as usize], -50.0, "ends in a pause: {found:?}");
    }

    #[test]
    fn a_loud_part_in_a_silent_recording_is_found() {
        for (secs, len) in [(80, 4), (3_600, 20)] {
            let mut loud = vec![-75.0; secs * RATE];
            loud[50 * RATE..(50 + len) * RATE].fill(-22.0);
            let found = pick(secs as u64 * 1000, &loud, &[], 10);
            check(&found, secs as u64 * 1000);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].start < 50_000 && found[0].end >= (50 + len as u64) * 1000, "{found:?}");
        }
        assert!(pick(80_000, &vec![-75.0; 80 * RATE], &[], 10).is_empty());
        assert!(pick(80_000, &[], &[], 10).is_empty());
    }

    #[test]
    fn chat_is_late_so_the_clip_is_what_came_before_it() {
        let found = pick(600_000, &talk(600, &[]), &[Mark { at: 200_000, kind: WhyKind::ChatSpike }], 10);
        check(&found, 600_000);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].start <= 190_000 && found[0].end >= 194_000, "{found:?}");
        assert_eq!(found[0].why, vec![WhyKind::ChatSpike]);
    }

    #[test]
    fn close_peaks_are_one_moment_and_far_ones_are_not() {
        let near = pick(600_000, &talk(600, &[(100, 105), (118, 123)]), &[], 10);
        assert_eq!(near.len(), 1, "{near:?}");
        assert!(near[0].start < 100_000 && near[0].end >= 123_000, "{near:?}");
        let far = pick(600_000, &talk(600, &[(100, 105), (220, 225)]), &[], 10);
        assert_eq!(far.len(), 2, "{far:?}");
        check(&far, 600_000);
    }

    #[test]
    fn a_marked_shout_beats_a_plain_one_and_the_best_are_kept() {
        let loud = talk(1200, &[(100, 104), (400, 404), (700, 704)]);
        let marks = [Mark { at: 705_000, kind: WhyKind::Manual }];
        let all = pick(1_200_000, &loud, &marks, 10);
        check(&all, 1_200_000);
        assert_eq!(all.len(), 3);
        assert!(all[2].score > all[0].score && all[2].why[0] == WhyKind::Manual, "{all:?}");
        let one = pick(1_200_000, &loud, &marks, 1);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].start, all[2].start);
    }

    #[test]
    fn long_loud_parts_and_the_ends_of_the_file_stay_in_bounds() {
        check(&pick(600_000, &talk(600, &[(50, 400)]), &[], 10), 600_000);
        let edges = pick(120_500, &talk(121, &[(0, 4), (117, 121)]), &[Mark { at: 1_000, kind: WhyKind::Raid }], 10);
        check(&edges, 120_500);
        assert_eq!(edges.len(), 2, "{edges:?}");
        // A recording shorter than a reel, a mark past its end, and fewer readings than seconds.
        assert_eq!(stand_out(8_000, &talk(8, &[(3, 6)]), &[Mark { at: 5_000, kind: WhyKind::Manual }], 10), vec![]);
        assert_eq!(stand_out(60_000, &talk(60, &[]), &[Mark { at: 900_000, kind: WhyKind::Manual }], 10), vec![]);
        check(&pick(60_000, &talk(20, &[]), &[Mark { at: 50_000, kind: WhyKind::Manual }], 10), 60_000);
    }

    #[test]
    fn a_length_nobody_could_have_recorded_is_cut_down() {
        assert!(pick(u64::MAX, &[], &[], 10).is_empty());
    }

    #[test]
    fn a_moment_a_mark_made_says_so() {
        let marks = [Mark { at: 75_000, kind: WhyKind::Manual }];
        let found = pick(120_000, &talk(120, &[(65, 88)]), &marks, 10);
        assert!(found.len() > 1 && found.iter().all(|m| !m.why.is_empty()), "{found:?}");
    }

    #[test]
    fn every_mix_of_marks_keeps_the_rules() {
        // A small fixed generator: the same cases every run.
        let mut seed = 7_u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let kinds =
            [WhyKind::ChatSpike, WhyKind::BigTip, WhyKind::Raid, WhyKind::Manual, WhyKind::Laugh, WhyKind::Words];
        for _ in 0..400 {
            let secs = 1 + next(900) as usize;
            let total = secs as u64 * 1000 - next(1000);
            let loud: Vec<(usize, usize)> = (0..next(9))
                .map(|_| {
                    let a = next(secs as u64) as usize;
                    (a, a + next(60) as usize)
                })
                .collect();
            let marks: Vec<Mark> = (0..next(12))
                .map(|_| Mark { at: next(total + 5_000), kind: kinds[next(kinds.len() as u64) as usize] })
                .collect();
            let found = pick(total, &talk(secs, &loud), &marks, 10);
            assert!(found.len() <= MAX_MOMENTS);
            for m in &found {
                assert!(m.end <= total && (MIN_LEN..=MAX_LEN).contains(&(m.end - m.start)), "{m:?} of {total}");
            }
            for w in found.windows(2) {
                assert!(w[0].end <= w[1].start, "{w:?}");
            }
        }
    }

    #[test]
    fn words_in_three_ways_of_speaking() {
        assert_eq!(said("Bro, NO WAY!"), Some(WhyKind::Words));
        assert_eq!(said("arre bhai, kya shot tha"), Some(WhyKind::Words));
        assert_eq!(said("अरे भाई, क्या शॉट था"), Some(WhyKind::Words));
        assert_eq!(said("Let\u{2019}s go!"), Some(WhyKind::Words));
        assert_eq!(said("[Laughter]"), Some(WhyKind::Laugh));
        assert_eq!(said("hahaha stop"), Some(WhyKind::Laugh));
        assert_eq!(said("there is no wayne here"), None);
        assert_eq!(said(""), None);
    }
}
