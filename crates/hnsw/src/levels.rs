//! The random level of a new node.

/// `std::minstd_rand`, the default engine of libc++, with its default seed.
#[derive(Clone, Debug)]
pub(crate) struct LevelGenerator(u64);

impl LevelGenerator {
    const MULTIPLIER: u64 = 48271;
    const MODULUS: u64 = 2_147_483_647;

    pub const fn new() -> Self {
        Self(1)
    }

    fn next(&mut self) -> f64 {
        self.0 = self.0 * Self::MULTIPLIER % Self::MODULUS;
        (self.0 - 1) as f64
    }

    /// `std::generate_canonical<double, 53>`: two draws of the engine make one number.
    fn uniform(&mut self) -> f64 {
        const RANGE: f64 = (LevelGenerator::MODULUS - 1) as f64;
        let low = self.next();
        let sum = low + self.next() * RANGE;
        sum / (RANGE * RANGE)
    }

    /// Exponentially distributed: each level has `1 / m` of the nodes of the one below.
    pub fn level(&mut self, inverse_log_m: f64) -> i16 {
        (-self.uniform().ln() * inverse_log_m) as i16
    }
}
