//! Decisions of the sync engine. Nothing here touches a disk, a clock or the network.

pub mod cleanup;
pub mod exclusions;
pub mod names;
pub mod rules;

/// Small repeatable random numbers for the simulations.
#[cfg(test)]
pub(crate) struct Rng(pub u64);

#[cfg(test)]
impl Rng {
    pub fn below(&mut self, n: usize) -> usize {
        // SplitMix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

/// Runs a simulation for many seeds on all cores. SIM_FACTOR=20 makes it 20 times longer.
#[cfg(test)]
pub(crate) fn for_seeds<T: Send>(count: u64, run: impl Fn(u64) -> T + Sync) -> Vec<T> {
    let factor = std::env::var("SIM_FACTOR").map_or(1, |f| f.parse().expect("a number"));
    let count = count * factor;
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get() as u64);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                let run = &run;
                scope.spawn(move || {
                    (t..count)
                        .step_by(threads as usize)
                        .map(run)
                        .collect::<Vec<T>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("the simulation failed"))
            .collect()
    })
}
