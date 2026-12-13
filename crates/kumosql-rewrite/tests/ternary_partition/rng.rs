//! A tiny seeded generator (SplitMix64). Self-contained so a case seed replays bit for bit, independent of
//! any crate version.

#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    /// The seed of case `index` of a suite run with `suite_seed`. Every case is generated from its own seed
    /// alone, so one case replays without the cases before it.
    pub fn case_seed(suite_seed: u64, index: u64) -> u64 {
        let mut r =
            Rng(suite_seed ^ 0x7e57_7e57_0000_0000 ^ index.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        r.next_u64()
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n > 0`).
    pub fn below(&mut self, n: usize) -> usize {
        assert!(n > 0, "below(0)");
        (self.next_u64() % n as u64) as usize
    }

    /// True with probability `percent / 100`.
    pub fn percent(&mut self, percent: u32) -> bool {
        (self.next_u64() % 100) < percent as u64
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    /// An independent generator for a named sub-stream (databases, chains...) of one case.
    pub fn fork(&mut self, stream: u64) -> Rng {
        Rng(self.next_u64() ^ stream.wrapping_mul(0xd6e8_feb8_6659_fd93))
    }
}
